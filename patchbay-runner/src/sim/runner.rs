use std::{
    collections::{BTreeSet, HashMap},
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::{Duration, Instant, SystemTime},
};

use anyhow::{anyhow, bail, Context, Result};
use patchbay::{config::LabConfig, Lab};
use patchbay_utils::assets::{
    parse_binary_overrides, resolve_binary_source_path, BinaryOverride, PathResolveMode,
};
use serde::Serialize;

use crate::sim::{
    build::{build_local_binaries, build_local_binary, build_or_fetch_binary, BuildArtifact},
    capture::CaptureStore,
    env::SimEnv,
    progress::{
        collect_run_environment, format_timestamp, now_stamp, write_json, write_progress,
        write_sim_report, ManifestSimSummary, ProgressSim, RunProgress, SimRunReport,
    },
    report::{
        print_run_summary_table_for_runs, write_combined_results_for_runs, write_results,
        StepResultRecord,
    },
    steps::{execute_step, join_pump, step_action, step_device, step_id},
    topology::load_topology,
    BinarySpec, Guarded, PrepareSpec, SimFile, Step, StepEntry, StepGroupDef, StepResults,
    StepTemplateDef, UseStep,
};

// ─────────────────────────────────────────────
// State
// ─────────────────────────────────────────────

/// Mutable state threaded through the step executor.
pub struct SimState {
    pub(crate) lab: Lab,
    pub(crate) env: SimEnv,
    /// Processes spawned by generic `spawn` steps, keyed by step `id`.
    pub(crate) spawned: HashMap<String, GenericProcess>,
    /// Step result records collected from `[step.results]` mappings.
    pub(crate) step_results: Vec<StepResultRecord>,
    /// Persistent capture store shared with pump threads.
    pub(crate) captures: CaptureStore,
    /// Pending results specs for spawned processes (id → (StepResults, device)).
    pub(crate) spawn_results: HashMap<String, (StepResults, String)>,
    pub(crate) work_dir: PathBuf,
    pub(crate) sim_name: String,
    pub(crate) verbose: bool,
    /// Optional deadline for the entire sim. Steps should check this and bail early.
    pub(crate) deadline: Option<Instant>,
}

pub(crate) struct GenericProcess {
    pub(crate) child: Box<dyn crate::sim::steps::StepChild>,
    pub(crate) stdout_pump: Option<thread::JoinHandle<Result<()>>>,
    pub(crate) stderr_pump: Option<thread::JoinHandle<Result<()>>>,
    pub(crate) capture_reader: Option<thread::JoinHandle<Result<()>>>,
}

#[derive(Debug, Clone, Serialize)]
struct StepFailureInfo {
    index: usize,
    action: String,
    id: Option<String>,
    device: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct SimFailureInfo {
    phase: String,
    message: String,
    step: Option<StepFailureInfo>,
}

#[derive(Debug, Clone, Serialize)]
struct SimSetupSummary {
    sim_path: String,
    topology_ref: Option<String>,
    topology_mode: String,
    routers: usize,
    devices: usize,
    regions: usize,
    steps: usize,
}

#[derive(Debug, Clone, Serialize)]
struct SimLogEntry {
    node: String,
    kind: String,
    path: String,
}

#[derive(Debug, Clone, Serialize)]
struct SimSummary {
    sim: String,
    sim_dir: String,
    status: String,
    started_at: String,
    ended_at: String,
    runtime_ms: u128,
    setup: SimSetupSummary,
    logs: Vec<SimLogEntry>,
    error_line: Option<String>,
    error: Option<SimFailureInfo>,
}

#[derive(Debug, Clone)]
struct SimRunOutcome {
    sim_dir_name: String,
    summary: SimSummary,
    success: bool,
}

impl Drop for SimState {
    fn drop(&mut self) {
        for sp in self.spawned.values_mut() {
            let _ = sp.child.kill();
            let _ = sp.child.wait();
            if let Some(h) = sp.stdout_pump.take() {
                let _ = join_pump(h, "drop stdout pump");
            }
            if let Some(h) = sp.stderr_pump.take() {
                let _ = join_pump(h, "drop stderr pump");
            }
            if let Some(h) = sp.capture_reader.take() {
                let _ = join_pump(h, "drop capture reader");
            }
        }
    }
}

// ─────────────────────────────────────────────
// Entry point
// ─────────────────────────────────────────────

/// Expand one or more sim paths, run each sim, and write combined reports.
pub async fn run_sims(
    sim_inputs: Vec<PathBuf>,
    work_dir: PathBuf,
    binary_overrides: Vec<String>,
    verbose: bool,
    project_root: Option<PathBuf>,
    no_build: bool,
    sim_timeout: Option<Duration>,
) -> Result<()> {
    let sims = expand_sim_inputs(&sim_inputs)?;
    if sims.is_empty() {
        bail!("no sim files found");
    }
    let build_root = match project_root {
        Some(root) => root,
        None => std::env::current_dir().context("resolve current directory for build root")?,
    };
    let run_root = prepare_run_root(&work_dir)?;
    let assembled_binary_paths = Arc::new(
        assemble_binaries_for_run(&sims, &run_root, &binary_overrides, &build_root, no_build)
            .await?,
    );
    let run_start = SystemTime::now();
    let run_start_instant = Instant::now();
    let run_name = run_root
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("sim-run")
        .to_string();
    let sim_names: Vec<String> = sims
        .iter()
        .map(|sim| {
            sim.file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("sim")
                .to_string()
        })
        .collect();
    let mut progress = RunProgress {
        run: run_name.clone(),
        status: "running".to_string(),
        started_at: format_timestamp(run_start),
        updated_at: format_timestamp(run_start),
        total: sims.len(),
        completed: 0,
        ok: 0,
        error: 0,
        current_sim: sim_names.first().cloned(),
        simulations: sim_names
            .iter()
            .map(|sim| ProgressSim {
                sim: sim.clone(),
                status: "pending".to_string(),
                sim_dir: None,
                runtime_ms: None,
                sim_json: None,
                error: None,
            })
            .collect(),
    };
    write_progress(&run_root, &progress).await?;
    let initial_manifest =
        build_sim_report(&run_root, run_start, None, None, None, &progress, &[])?;
    write_sim_report(&run_root, &initial_manifest).await?;

    let mut sim_dir_names = Vec::new();
    let mut outcomes = Vec::new();
    for (idx, sim) in sims.into_iter().enumerate() {
        if let Some(item) = progress.simulations.get_mut(idx) {
            item.status = "running".to_string();
        }
        progress.current_sim = progress.simulations.get(idx).map(|s| s.sim.clone());
        progress.updated_at = format_timestamp(SystemTime::now());
        write_progress(&run_root, &progress).await?;

        let variant_outcomes = run_single_sim(
            sim,
            run_root.clone(),
            Arc::clone(&assembled_binary_paths),
            verbose,
            sim_timeout,
        )
        .await?;
        for outcome in variant_outcomes {
            sim_dir_names.push(outcome.sim_dir_name.clone());
            // Update progress for the original sim entry (first variant wins).
            if let Some(item) = progress.simulations.get_mut(idx) {
                if item.status == "running" || item.status == "pending" {
                    item.status = outcome.summary.status.clone();
                    item.sim_dir = Some(outcome.summary.sim_dir.clone());
                    item.runtime_ms = Some(outcome.summary.runtime_ms);
                    item.sim_json = Some(format!("{}/sim.json", outcome.summary.sim_dir));
                    item.sim = outcome.summary.sim.clone();
                    item.error = summarized_sim_error(&outcome.summary);
                }
            }
            progress.completed = outcomes.len() + 1;
            if outcome.success {
                progress.ok += 1;
            } else {
                progress.error += 1;
            }
            outcomes.push(outcome);
        }
        progress.current_sim = progress
            .simulations
            .iter()
            .find(|s| s.status == "pending")
            .map(|s| s.sim.clone());
        progress.updated_at = format_timestamp(SystemTime::now());
        write_progress(&run_root, &progress).await?;
        write_combined_results_for_runs(&run_root, &sim_dir_names)
            .await
            .context("write incremental combined results")?;
        let running_manifest =
            build_sim_report(&run_root, run_start, None, None, None, &progress, &outcomes)?;
        write_sim_report(&run_root, &running_manifest).await?;
    }
    write_combined_results_for_runs(&run_root, &sim_dir_names)
        .await
        .context("write combined results")?;
    print_run_summary_table_for_runs(&run_root, &sim_dir_names)
        .context("print run summary table")?;
    let run_end = SystemTime::now();
    progress.status = "done".to_string();
    progress.updated_at = format_timestamp(run_end);
    write_progress(&run_root, &progress).await?;
    let run_manifest = build_sim_report(
        &run_root,
        run_start,
        Some(run_end),
        Some(run_start_instant.elapsed()),
        Some(outcomes.iter().all(|o| o.success)),
        &progress,
        &outcomes,
    )?;
    write_sim_report(&run_root, &run_manifest).await?;
    let failed: Vec<&SimRunOutcome> = outcomes.iter().filter(|outcome| !outcome.success).collect();
    if !failed.is_empty() {
        let mut msg = String::from("one or more simulations failed:");
        for outcome in failed {
            let detail = summarized_sim_error(&outcome.summary)
                .unwrap_or_else(|| "unknown error".to_string());
            msg.push_str(&format!(
                "\n- {} ({}): {}",
                outcome.summary.sim, outcome.summary.sim_dir, detail
            ));
        }
        msg.push_str(&format!(
            "\nsee {}",
            run_root.join("manifest.json").display()
        ));
        bail!("{msg}");
    }
    Ok(())
}

/// Resolve sims and build assets only (no lab/network execution).
pub async fn prepare_sims(
    sim_inputs: Vec<PathBuf>,
    work_dir: PathBuf,
    binary_overrides: Vec<String>,
    project_root: Option<PathBuf>,
    no_build: bool,
) -> Result<()> {
    let sims = expand_sim_inputs(&sim_inputs)?;
    if sims.is_empty() {
        bail!("no sim files found");
    }
    let build_root = match project_root {
        Some(root) => root,
        None => std::env::current_dir().context("resolve current directory for build root")?,
    };
    let run_root = prepare_run_root(&work_dir)?;
    build_prepare_assets_for_run(&sims, &build_root, &run_root, no_build).await?;
    let assembled =
        assemble_binaries_for_run(&sims, &run_root, &binary_overrides, &build_root, no_build)
            .await?;
    println!(
        "prepared {} simulations and {} binaries under {}",
        sims.len(),
        assembled.len(),
        run_root.display()
    );
    Ok(())
}

async fn run_single_sim(
    sim_path: PathBuf,
    run_root: PathBuf,
    assembled_binary_paths: Arc<HashMap<String, PathBuf>>,
    verbose: bool,
    sim_timeout: Option<Duration>,
) -> Result<Vec<SimRunOutcome>> {
    let fallback_sim_name = sim_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("sim")
        .to_string();

    // Parse TOML to value tree, expand matrix, then deserialize each variant.
    let text = match std::fs::read_to_string(&sim_path) {
        Ok(t) => t,
        Err(err) => {
            let outcome = finalize_failed_sim(
                &run_root,
                &sim_path,
                &fallback_sim_name,
                format_timestamp(SystemTime::now()),
                Duration::ZERO,
                SimFailureInfo {
                    phase: "read-sim".to_string(),
                    message: err.to_string(),
                    step: None,
                },
                base_setup_summary(&sim_path),
            )
            .await?;
            return Ok(vec![outcome]);
        }
    };

    let root_table = match toml::from_str::<toml::value::Table>(&text) {
        Ok(t) => t,
        Err(err) => {
            let outcome = finalize_failed_sim(
                &run_root,
                &sim_path,
                &fallback_sim_name,
                format_timestamp(SystemTime::now()),
                Duration::ZERO,
                SimFailureInfo {
                    phase: "parse-sim".to_string(),
                    message: err.to_string(),
                    step: None,
                },
                base_setup_summary(&sim_path),
            )
            .await?;
            return Ok(vec![outcome]);
        }
    };

    let expanded_tables = match crate::sim::matrix::expand_matrix(root_table) {
        Ok(t) => t,
        Err(err) => {
            let outcome = finalize_failed_sim(
                &run_root,
                &sim_path,
                &fallback_sim_name,
                format_timestamp(SystemTime::now()),
                Duration::ZERO,
                SimFailureInfo {
                    phase: "matrix-expand".to_string(),
                    message: err.to_string(),
                    step: None,
                },
                base_setup_summary(&sim_path),
            )
            .await?;
            return Ok(vec![outcome]);
        }
    };

    let mut all_outcomes = Vec::new();
    for table in expanded_tables {
        let outcome = run_single_sim_variant(
            &sim_path,
            &fallback_sim_name,
            table,
            &run_root,
            Arc::clone(&assembled_binary_paths),
            verbose,
            sim_timeout,
        )
        .await?;
        all_outcomes.push(outcome);
    }
    Ok(all_outcomes)
}

async fn run_single_sim_variant(
    sim_path: &Path,
    fallback_sim_name: &str,
    table: toml::value::Table,
    run_root: &Path,
    assembled_binary_paths: Arc<HashMap<String, PathBuf>>,
    verbose: bool,
    sim_timeout: Option<Duration>,
) -> Result<SimRunOutcome> {
    let started_at = SystemTime::now();
    let started_at_str = format_timestamp(started_at);
    let started_instant = Instant::now();

    let parsed_sim: SimFile = match toml::Value::Table(table).try_into() {
        Ok(sim) => sim,
        Err(err) => {
            return finalize_failed_sim(
                run_root,
                sim_path,
                fallback_sim_name,
                started_at_str,
                started_instant.elapsed(),
                SimFailureInfo {
                    phase: "parse-sim".to_string(),
                    message: err.to_string(),
                    step: None,
                },
                base_setup_summary(sim_path),
            )
            .await;
        }
    };

    let sim_name = if parsed_sim.sim.name.is_empty() {
        fallback_sim_name.to_string()
    } else {
        parsed_sim.sim.name.clone()
    };
    let setup = setup_summary_from_sim(sim_path, &parsed_sim);
    let run_work_dir = prepare_sim_dir(run_root, &sim_name)?;
    tokio::fs::create_dir_all(&run_work_dir)
        .await
        .context("create work dir")?;

    let execute = execute_single_sim(
        sim_path,
        &run_work_dir,
        &sim_name,
        parsed_sim,
        setup.clone(),
        assembled_binary_paths,
        verbose,
        sim_timeout.map(|t| Instant::now() + t),
    )
    .await;

    match execute {
        Ok(resolved_setup) => {
            let summary = SimSummary {
                sim: sim_name,
                sim_dir: run_work_dir
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("sim")
                    .to_string(),
                status: "ok".to_string(),
                started_at: started_at_str,
                ended_at: format_timestamp(SystemTime::now()),
                runtime_ms: started_instant.elapsed().as_millis(),
                setup: resolved_setup,
                logs: collect_sim_logs(&run_work_dir)?,
                error_line: None,
                error: None,
            };
            write_sim_summary(&run_work_dir, &summary).await?;
            Ok(SimRunOutcome {
                sim_dir_name: summary.sim_dir.clone(),
                summary,
                success: true,
            })
        }
        Err(err) => {
            let error_line = find_last_error_line_in_out_logs(&run_work_dir);
            let mut failure = extract_failure_info(&err);
            if let Some(line) = error_line.clone() {
                failure.message = line;
            }
            let resolved_setup = setup_topology_summary(&setup, None);
            let summary = SimSummary {
                sim: sim_name,
                sim_dir: run_work_dir
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("sim")
                    .to_string(),
                status: "error".to_string(),
                started_at: started_at_str,
                ended_at: format_timestamp(SystemTime::now()),
                runtime_ms: started_instant.elapsed().as_millis(),
                setup: resolved_setup,
                logs: collect_sim_logs(&run_work_dir).unwrap_or_default(),
                error_line,
                error: Some(failure),
            };
            write_sim_summary(&run_work_dir, &summary).await?;
            Ok(SimRunOutcome {
                sim_dir_name: summary.sim_dir.clone(),
                summary,
                success: false,
            })
        }
    }
}

fn expand_sim_inputs(inputs: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut sims = Vec::new();
    for input in inputs {
        if input.is_file() {
            sims.push(input.clone());
            continue;
        }
        if input.is_dir() {
            let mut dir_sims = Vec::new();
            collect_toml_files(input, &mut dir_sims)?;
            dir_sims.sort();
            sims.extend(dir_sims);
            continue;
        }
        bail!("sim input path does not exist: {}", input.display());
    }
    sims.sort();
    sims.dedup();
    Ok(sims)
}

/// Recursively collect `*.toml` files from a directory.
fn collect_toml_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for ent in std::fs::read_dir(dir).with_context(|| format!("read sim dir {}", dir.display()))? {
        let ent = ent?;
        let path = ent.path();
        if path.is_dir() {
            collect_toml_files(&path, out)?;
        } else if path.is_file() && path.extension().and_then(|s| s.to_str()) == Some("toml") {
            out.push(path);
        }
    }
    Ok(())
}

async fn assemble_binaries_for_run(
    sims: &[PathBuf],
    run_root: &Path,
    binary_overrides: &[String],
    build_root: &Path,
    no_build: bool,
) -> Result<HashMap<String, PathBuf>> {
    let overrides = parse_binary_overrides(binary_overrides)
        .with_context(|| "step=parse-binary-overrides".to_string())?;
    let mut merged_specs: HashMap<String, BinarySpec> = HashMap::new();
    let mut first_seen: HashMap<String, PathBuf> = HashMap::new();

    for sim_path in sims {
        let sim_text = std::fs::read_to_string(sim_path)
            .with_context(|| format!("read sim {}", sim_path.display()))?;
        let sim: SimFile = toml::from_str(&sim_text)
            .with_context(|| format!("parse sim {}", sim_path.display()))?;
        let (_, _, extends_binaries, _) = load_extends(&sim, sim_path)
            .with_context(|| format!("resolve extends for {}", sim_path.display()))?;
        let local_specs = merge_binary_specs(extends_binaries, sim.binaries.clone());

        for (name, spec) in local_specs {
            if overrides.contains_key(&name) {
                continue;
            }
            if let Some(existing) = merged_specs.get(&name) {
                if existing != &spec {
                    let first = first_seen
                        .get(&name)
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "<unknown>".to_string());
                    bail!(
                        "duplicate binary spec '{}' differs across sims: {} vs {}",
                        name,
                        first,
                        sim_path.display()
                    );
                }
                continue;
            }
            first_seen.insert(name.clone(), sim_path.clone());
            merged_specs.insert(name, spec);
        }
    }

    let assemble_dir = run_root.join(".assemble");
    tokio::fs::create_dir_all(&assemble_dir)
        .await
        .with_context(|| format!("create {}", assemble_dir.display()))?;

    let binary_names = merged_binary_names(&merged_specs, &overrides);
    let mut out = HashMap::new();
    for name in binary_names {
        let path = resolve_binary_path(
            &name,
            &merged_specs,
            &overrides,
            &assemble_dir,
            build_root,
            no_build,
        )
        .await
        .with_context(|| format!("assemble binary '{}'", name))?;
        tracing::info!(name = %name, path = %path.display(), "binary assembled");
        out.insert(name, path);
    }
    Ok(out)
}

async fn build_prepare_assets_for_run(
    sims: &[PathBuf],
    build_root: &Path,
    run_root: &Path,
    no_build: bool,
) -> Result<()> {
    let mut requests: Vec<BuildArtifact> = Vec::new();
    for sim_path in sims {
        let sim_text = std::fs::read_to_string(sim_path)
            .with_context(|| format!("read sim {}", sim_path.display()))?;
        let sim: SimFile = toml::from_str(&sim_text)
            .with_context(|| format!("parse sim {}", sim_path.display()))?;
        let (_, _, _, extends_prepares) = load_extends(&sim, sim_path)
            .with_context(|| format!("resolve extends for {}", sim_path.display()))?;
        for prep in extends_prepares.into_iter().chain(sim.prepare.clone()) {
            if prepare_mode(&prep)? != "build" {
                continue;
            }
            for ex in &prep.examples {
                requests.push(BuildArtifact {
                    name: ex.clone(),
                    example: Some(ex.clone()),
                    bin: None,
                    features: prep.features.clone(),
                    all_features: prep.all_features,
                });
            }
            for bin in &prep.bins {
                requests.push(BuildArtifact {
                    name: bin.clone(),
                    example: None,
                    bin: Some(bin.clone()),
                    features: prep.features.clone(),
                    all_features: prep.all_features,
                });
            }
        }
    }
    requests.sort_by_key(|r| {
        format!(
            "{}|{}|{}|{}|{}",
            r.example.clone().unwrap_or_default(),
            r.bin.clone().unwrap_or_default(),
            r.all_features,
            r.features.join(","),
            r.name
        )
    });
    requests.dedup_by(|a, b| {
        a.example == b.example
            && a.bin == b.bin
            && a.features == b.features
            && a.all_features == b.all_features
    });

    if requests.is_empty() {
        return Ok(());
    }

    let prep_dir = run_root.join(".prepare");
    tokio::fs::create_dir_all(&prep_dir)
        .await
        .with_context(|| format!("create {}", prep_dir.display()))?;
    if no_build {
        for req in requests {
            let spec = BinarySpec {
                name: req.name.clone(),
                mode: Some("target".to_string()),
                path: None,
                url: None,
                repo: None,
                commit: None,
                example: req.example.clone(),
                bin: req.bin.clone(),
                features: vec![],
                all_features: false,
            };
            let _ = build_or_fetch_binary(&spec, &prep_dir, build_root, true).await?;
        }
        return Ok(());
    }

    let mut grouped: HashMap<(bool, String), Vec<BuildArtifact>> = HashMap::new();
    for req in requests {
        let key = (req.all_features, req.features.join(","));
        grouped.entry(key).or_default().push(req);
    }
    for group in grouped.values() {
        let _ = build_local_binaries(group, build_root, &prep_dir).await?;
    }
    Ok(())
}

fn prepare_mode(prep: &PrepareSpec) -> Result<&str> {
    match prep.mode.as_deref() {
        Some(mode) => Ok(mode),
        None => Ok("build"),
    }
}

fn prepare_run_root(work_root: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(work_root)
        .with_context(|| format!("create work root {}", work_root.display()))?;
    let stamp = now_stamp();
    let run_base = format!("run-{}", stamp);
    let run_dir = create_unique_dir(work_root, &run_base)?;
    let run_name = run_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&run_base)
        .to_string();

    let latest = work_root.join("latest");
    if latest.exists() || std::fs::symlink_metadata(&latest).is_ok() {
        let _ = std::fs::remove_file(&latest);
        let _ = std::fs::remove_dir_all(&latest);
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(Path::new(&run_name), &latest)
        .with_context(|| format!("create latest symlink {}", latest.display()))?;
    #[cfg(not(unix))]
    {
        let _ = std::fs::remove_dir_all(&latest);
        std::fs::create_dir_all(&latest)
            .with_context(|| format!("create latest dir {}", latest.display()))?;
    }
    Ok(run_dir)
}

fn prepare_sim_dir(run_root: &Path, sim_name: &str) -> Result<PathBuf> {
    let sim_base = patchbay::util::sanitize_for_path_component(sim_name);
    create_unique_dir(run_root, &sim_base)
}

fn create_unique_dir(parent: &Path, base: &str) -> Result<PathBuf> {
    let mut name = base.to_string();
    let mut path = parent.join(&name);
    let mut n = 1u32;
    loop {
        match std::fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                name = format!("{base}-{n}");
                path = parent.join(&name);
                n += 1;
            }
            Err(err) => return Err(err).with_context(|| format!("create dir {}", path.display())),
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_single_sim(
    sim_path: &Path,
    run_work_dir: &Path,
    sim_name: &str,
    sim: SimFile,
    setup_base: SimSetupSummary,
    assembled_binary_paths: Arc<HashMap<String, PathBuf>>,
    verbose: bool,
    deadline: Option<Instant>,
) -> Result<SimSetupSummary> {
    // ── Load extends (templates, groups, binaries) ───────────────────────
    let (templates, groups, _extends_binaries, _extends_prepare) =
        load_extends(&sim, sim_path).with_context(|| "step=load-extends".to_string())?;

    // ── Load topology ────────────────────────────────────────────────────
    let topo = load_topology(&sim, sim_path).with_context(|| "step=load-topology".to_string())?;
    let counts = device_counts(&topo);
    let setup = setup_topology_summary(&setup_base, Some(&topo));

    // ── Build lab ────────────────────────────────────────────────────────
    let lab = Lab::builder()
        .outdir(patchbay::OutDir::Exact(run_work_dir.to_path_buf()))
        .label(sim_name)
        .config(topo)
        .build()
        .await
        .context("step=configure-lab")?;

    // ── Build env vars ───────────────────────────────────────────────────
    let bin_strs: HashMap<String, String> = assembled_binary_paths
        .iter()
        .map(|(k, v)| (k.clone(), v.to_string_lossy().into_owned()))
        .collect();
    let env = SimEnv::new(lab.env_vars(), bin_strs);

    let captures = CaptureStore::new();
    let mut state = SimState {
        lab,
        env,
        spawned: HashMap::new(),
        step_results: vec![],
        captures,
        spawn_results: HashMap::new(),
        work_dir: run_work_dir.to_path_buf(),
        sim_name: sim_name.to_string(),
        verbose,
        deadline,
    };

    // ── Expand step templates and groups ─────────────────────────────────
    let steps = expand_steps(sim.raw_steps, &templates, &groups, sim_path)
        .with_context(|| "step=expand-steps".to_string())?;
    let steps = expand_counted_steps(steps, &counts);

    // ── Execute steps ────────────────────────────────────────────────────
    for (idx, g) in steps.iter().enumerate() {
        if g.is_skipped() {
            tracing::debug!(action = step_action(&g.step), when = ?g.when, "step: skipped (when=false)");
            continue;
        }
        if let Err(err) = execute_step(&mut state, &g.step).await {
            let step_info = StepFailureInfo {
                index: idx,
                action: step_action(&g.step).to_string(),
                id: step_id(&g.step).map(|s| s.to_string()),
                device: step_device(&g.step).map(|s| s.to_string()),
            };
            return Err(err).context(format!(
                "step-failed:{}",
                serialize_step_failure(&step_info)
            ));
        }
    }

    // Kill any dangling spawned processes.
    for sp in state.spawned.values_mut() {
        let _ = sp.child.kill();
        let _ = sp.child.wait();
    }

    // ── Write results ────────────────────────────────────────────────────
    write_results(&state.work_dir, &state.sim_name, &state.step_results)
        .await
        .context("step=write-results")?;

    Ok(setup)
}

fn base_setup_summary(sim_path: &Path) -> SimSetupSummary {
    SimSetupSummary {
        sim_path: sim_path.display().to_string(),
        topology_ref: None,
        topology_mode: "inline".to_string(),
        routers: 0,
        devices: 0,
        regions: 0,
        steps: 0,
    }
}

fn setup_summary_from_sim(sim_path: &Path, sim: &SimFile) -> SimSetupSummary {
    let mut setup = base_setup_summary(sim_path);
    setup.topology_ref = sim.sim.topology.clone();
    setup.topology_mode = if setup.topology_ref.is_some() {
        "external".to_string()
    } else {
        "inline".to_string()
    };
    setup.routers = sim.topology.router.len();
    setup.devices = sim.topology.device.len();
    setup.regions = sim.topology.region.as_ref().map(|r| r.len()).unwrap_or(0);
    setup.steps = sim.raw_steps.len();
    setup
}

fn setup_topology_summary(base: &SimSetupSummary, topo: Option<&LabConfig>) -> SimSetupSummary {
    let mut setup = base.clone();
    if let Some(topo) = topo {
        setup.routers = topo.router.len();
        setup.devices = topo.device.len();
        setup.regions = topo.region.as_ref().map(|r| r.len()).unwrap_or(0);
    }
    setup
}

async fn finalize_failed_sim(
    run_root: &Path,
    sim_path: &Path,
    sim_name: &str,
    started_at_str: String,
    elapsed: Duration,
    mut failure: SimFailureInfo,
    setup: SimSetupSummary,
) -> Result<SimRunOutcome> {
    let run_work_dir = prepare_sim_dir(run_root, sim_name)?;
    tokio::fs::create_dir_all(&run_work_dir)
        .await
        .context("create failed sim work dir")?;
    let error_line = find_last_error_line_in_out_logs(&run_work_dir);
    if let Some(line) = error_line.clone() {
        failure.message = line;
    }
    let summary = SimSummary {
        sim: sim_name.to_string(),
        sim_dir: run_work_dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("sim")
            .to_string(),
        status: "error".to_string(),
        started_at: started_at_str,
        ended_at: format_timestamp(SystemTime::now()),
        runtime_ms: elapsed.as_millis(),
        setup: SimSetupSummary {
            sim_path: sim_path.display().to_string(),
            ..setup
        },
        logs: collect_sim_logs(&run_work_dir).unwrap_or_default(),
        error_line,
        error: Some(failure),
    };
    write_sim_summary(&run_work_dir, &summary).await?;
    Ok(SimRunOutcome {
        sim_dir_name: summary.sim_dir.clone(),
        summary,
        success: false,
    })
}

async fn write_sim_summary(run_work_dir: &Path, summary: &SimSummary) -> Result<()> {
    write_json(run_work_dir.join("sim.json"), summary).await
}

fn build_sim_report(
    run_root: &Path,
    started_at: SystemTime,
    ended_at: Option<SystemTime>,
    elapsed: Option<Duration>,
    success: Option<bool>,
    progress: &RunProgress,
    outcomes: &[SimRunOutcome],
) -> Result<SimRunReport> {
    let run = run_root
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("sim-run")
        .to_string();
    let mut by_sim_dir: HashMap<&str, &SimRunOutcome> = HashMap::new();
    for outcome in outcomes {
        by_sim_dir.insert(outcome.summary.sim_dir.as_str(), outcome);
    }
    let simulations = progress
        .simulations
        .iter()
        .map(|sim| {
            let runtime_ms = sim.runtime_ms.or_else(|| {
                sim.sim_dir.as_deref().and_then(|dir| {
                    by_sim_dir
                        .get(dir)
                        .map(|outcome| outcome.summary.runtime_ms)
                })
            });
            ManifestSimSummary {
                sim: sim.sim.clone(),
                sim_dir: sim.sim_dir.clone().unwrap_or_default(),
                status: sim.status.clone(),
                runtime_ms,
                sim_json: sim.sim_json.clone(),
                error: sim.error.clone().or_else(|| {
                    sim.sim_dir
                        .as_deref()
                        .and_then(|dir| by_sim_dir.get(dir))
                        .and_then(|outcome| summarized_sim_error(&outcome.summary))
                }),
            }
        })
        .collect();
    Ok(SimRunReport {
        run,
        started_at: format_timestamp(started_at),
        status: progress.status.clone(),
        ended_at: ended_at.map(format_timestamp),
        runtime_ms: elapsed.map(|e| e.as_millis()),
        success,
        environment: collect_run_environment()?,
        simulations,
    })
}

fn serialize_step_failure(step: &StepFailureInfo) -> String {
    format!(
        "index={};action={};id={};device={}",
        step.index,
        step.action,
        step.id.as_deref().unwrap_or(""),
        step.device.as_deref().unwrap_or("")
    )
}

#[allow(clippy::collapsible_match)]
fn parse_step_failure(raw: &str) -> Option<StepFailureInfo> {
    let mut index = None;
    let mut action = None;
    let mut id = None;
    let mut device = None;
    for part in raw.split(';') {
        let (k, v) = part.split_once('=')?;
        match k {
            "index" => index = v.parse::<usize>().ok(),
            "action" => action = Some(v.to_string()),
            "id" if !v.is_empty() => id = Some(v.to_string()),
            "device" if !v.is_empty() => device = Some(v.to_string()),
            _ => {}
        }
    }
    Some(StepFailureInfo {
        index: index?,
        action: action?,
        id,
        device,
    })
}

fn extract_failure_info(err: &anyhow::Error) -> SimFailureInfo {
    let mut phase = "run".to_string();
    let mut step = None;
    for cause in err.chain() {
        let msg = cause.to_string();
        if let Some(raw) = msg.strip_prefix("step-failed:") {
            if let Some(parsed) = parse_step_failure(raw) {
                phase = "step".to_string();
                step = Some(parsed);
                break;
            }
        } else if let Some(raw) = msg.strip_prefix("step=") {
            phase = raw.to_string();
        }
    }
    SimFailureInfo {
        phase,
        message: format!("{err:#}"),
        step,
    }
}

fn summarized_sim_error(summary: &SimSummary) -> Option<String> {
    summary
        .error_line
        .clone()
        .or_else(|| summary.error.as_ref().map(|e| e.message.clone()))
}

fn find_last_error_line_in_out_logs(run_work_dir: &Path) -> Option<String> {
    let mut logs = Vec::new();
    collect_error_log_paths(run_work_dir, &mut logs);
    logs.sort();
    let mut last: Option<String> = None;
    for path in logs {
        if let Some(line) = last_error_line_in_file(&path) {
            last = Some(line);
        }
    }
    last
}

fn collect_error_log_paths(dir: &Path, out: &mut Vec<PathBuf>) {
    let read = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(_) => return,
    };
    for ent in read.flatten() {
        let path = ent.path();
        if path.is_dir() {
            collect_error_log_paths(&path, out);
            continue;
        }
        if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
            if name == "stderr.log" || name == "stdout.log" || name == "out.log" {
                out.push(path);
            }
        }
    }
}

fn last_error_line_in_file(path: &Path) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    let mut last = None;
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        if line.to_ascii_lowercase().contains("error") {
            last = Some(line);
        }
    }
    last
}

fn merge_binary_specs(
    shared: Vec<BinarySpec>,
    inline: Vec<BinarySpec>,
) -> HashMap<String, BinarySpec> {
    let mut merged = HashMap::new();
    for spec in shared.into_iter().chain(inline) {
        merged.insert(spec.name.clone(), spec);
    }
    merged
}

fn merged_binary_names(
    specs: &HashMap<String, BinarySpec>,
    overrides: &HashMap<String, BinaryOverride>,
) -> Vec<String> {
    let mut names = BTreeSet::new();
    names.extend(specs.keys().cloned());
    names.extend(overrides.keys().cloned());
    names.into_iter().collect()
}

async fn resolve_binary_path(
    name: &str,
    specs: &HashMap<String, BinarySpec>,
    overrides: &HashMap<String, BinaryOverride>,
    work_dir: &Path,
    build_root: &Path,
    no_build: bool,
) -> Result<PathBuf> {
    if let Some(override_mode) = overrides.get(name) {
        return match override_mode {
            BinaryOverride::Build(src) => {
                if no_build {
                    resolve_no_build_override_artifact(name, src)
                } else {
                    let artifact = BuildArtifact {
                        name: name.to_string(),
                        example: None,
                        bin: None,
                        features: vec![],
                        all_features: false,
                    };
                    build_local_binary(&artifact, src, work_dir).await
                }
            }
            BinaryOverride::Fetch(url) => {
                let spec = BinarySpec {
                    name: name.to_string(),
                    mode: Some("fetch".to_string()),
                    path: None,
                    url: Some(url.clone()),
                    repo: None,
                    commit: None,
                    example: None,
                    bin: None,
                    features: vec![],
                    all_features: false,
                };
                build_or_fetch_binary(&spec, work_dir, build_root, no_build).await
            }
            BinaryOverride::Path(src) => stage_override_binary(name, src, work_dir).await,
        };
    }

    let spec = specs
        .get(name)
        .ok_or_else(|| anyhow!("no binary source configured for '{}'", name))?;
    build_or_fetch_binary(spec, work_dir, build_root, no_build).await
}

async fn stage_override_binary(name: &str, source: &Path, work_dir: &Path) -> Result<PathBuf> {
    let resolved = resolve_binary_source_path(source, PathResolveMode::from_env())?;
    if !resolved.exists() {
        bail!(
            "binary override path for '{}' does not exist: {}",
            name,
            resolved.display()
        );
    }
    if resolved.is_dir() {
        bail!(
            "binary override path for '{}' is a directory; use mode=build for directories",
            name
        );
    }
    let bins_dir = work_dir.join("bins");
    tokio::fs::create_dir_all(&bins_dir)
        .await
        .context("create bins dir for override")?;
    let staged = bins_dir.join(format!(
        "{}-override{}",
        name,
        resolved
            .extension()
            .map(|ext| format!(".{}", ext.to_string_lossy()))
            .unwrap_or_default()
    ));
    tokio::fs::copy(&resolved, &staged)
        .await
        .with_context(|| format!("copy override binary {}", resolved.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&staged)
            .context("stat staged override binary")?
            .permissions();
        perms.set_mode(perms.mode() | 0o111);
        std::fs::set_permissions(&staged, perms).context("chmod staged override binary")?;
    }
    Ok(staged)
}

fn resolve_no_build_override_artifact(name: &str, source_dir: &Path) -> Result<PathBuf> {
    let target_dir = std::process::Command::new("cargo")
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .current_dir(source_dir)
        .output()
        .context("cargo metadata for --no-build override")?;
    if !target_dir.status.success() {
        bail!(
            "--no-build: cargo metadata failed for override source {}",
            source_dir.display()
        );
    }
    let meta: serde_json::Value =
        serde_json::from_slice(&target_dir.stdout).context("parse cargo metadata output")?;
    let target = meta["target_directory"]
        .as_str()
        .ok_or_else(|| anyhow!("missing target_directory for {}", source_dir.display()))?;
    let mut base = PathBuf::from(target);
    if let Ok(rt) = std::env::var("RUST_TARGET") {
        if !rt.trim().is_empty() {
            base.push(rt.trim());
        }
    }
    base.push("release");
    let example = base.join("examples").join(name);
    if example.exists() {
        return Ok(example);
    }
    let bin = base.join(name);
    if bin.exists() {
        return Ok(bin);
    }
    bail!(
        "--no-build: expected override artifact '{}' not found at {} or {}",
        name,
        example.display(),
        bin.display()
    )
}

fn collect_sim_logs(sim_dir: &Path) -> Result<Vec<SimLogEntry>> {
    let nodes_dir = sim_dir.join("nodes");
    if !nodes_dir.is_dir() {
        return Ok(vec![]);
    }
    let mut out = Vec::new();
    for node_entry in std::fs::read_dir(&nodes_dir)
        .with_context(|| format!("read node dir {}", nodes_dir.display()))?
    {
        let node_entry = node_entry?;
        let node_path = node_entry.path();
        if !node_path.is_dir() {
            continue;
        }
        let Some(node_name) = node_path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        collect_node_logs(sim_dir, node_name, &node_path, &mut out)?;
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

fn collect_node_logs(
    sim_dir: &Path,
    node_name: &str,
    dir: &Path,
    out: &mut Vec<SimLogEntry>,
) -> Result<()> {
    for entry in
        std::fs::read_dir(dir).with_context(|| format!("read node logs {}", dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_node_logs(sim_dir, node_name, &path, out)?;
            continue;
        }
        let rel = path
            .strip_prefix(sim_dir)
            .with_context(|| format!("compute relative path for {}", path.display()))?;
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        let kind = if rel_str.ends_with(".qlog") || rel_str.contains("/qlog/") {
            "qlog"
        } else if rel_str.contains("/transfer-") {
            "transfer"
        } else {
            "text"
        };
        out.push(SimLogEntry {
            node: node_name.to_string(),
            kind: kind.to_string(),
            path: rel_str,
        });
    }
    Ok(())
}

// ─────────────────────────────────────────────
// Step expansion: extends, groups, templates
// ─────────────────────────────────────────────

/// Resolved definitions from `[[extends]]` files merged with inline definitions.
type ExtendsDefs = (
    HashMap<String, StepTemplateDef>,
    HashMap<String, StepGroupDef>,
    Vec<BinarySpec>,
    Vec<PrepareSpec>,
);

/// Load template and group definitions from `[[extends]]` files, merging with inline definitions.
/// Inline definitions override extends.
fn load_extends(sim: &SimFile, sim_path: &Path) -> Result<ExtendsDefs> {
    let mut templates: HashMap<String, StepTemplateDef> = HashMap::new();
    let mut groups: HashMap<String, StepGroupDef> = HashMap::new();
    let mut binaries: Vec<BinarySpec> = Vec::new();
    let mut prepares: Vec<PrepareSpec> = Vec::new();

    let sim_dir = sim_path.parent().unwrap_or(Path::new("."));
    for entry in &sim.extends {
        let candidates = [
            sim_dir.join(&entry.file),
            sim_dir.join("..").join(&entry.file),
            std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join(&entry.file),
        ];
        let chosen = candidates
            .iter()
            .find(|p| p.exists())
            .cloned()
            .ok_or_else(|| {
                anyhow!(
                    "extends file '{}' not found (checked: {}, {}, {})",
                    entry.file,
                    candidates[0].display(),
                    candidates[1].display(),
                    candidates[2].display()
                )
            })?;
        let text = std::fs::read_to_string(&chosen)
            .with_context(|| format!("read extends file {}", chosen.display()))?;
        let parsed: SimFile = toml::from_str(&text)
            .with_context(|| format!("parse extends file {}", chosen.display()))?;
        for t in parsed.step_templates {
            templates.entry(t.name.clone()).or_insert(t);
        }
        for g in parsed.step_groups {
            groups.entry(g.name.clone()).or_insert(g);
        }
        // Collect binary specs from extends file (inline sim binaries will override below).
        for b in parsed.binaries {
            binaries.push(b);
        }
        prepares.extend(parsed.prepare);
    }

    // Inline definitions override extends.
    for t in &sim.step_templates {
        templates.insert(t.name.clone(), t.clone());
    }
    for g in &sim.step_groups {
        groups.insert(g.name.clone(), g.clone());
    }

    Ok((templates, groups, binaries, prepares))
}

/// Normalize a raw TOML table so it uses `action` as the tag key.
/// If the table has `kind` but no `action`, copy `kind` → `action`.
fn normalize_step_table(table: &mut toml::value::Table) {
    if !table.contains_key("action") {
        if let Some(kind) = table.get("kind").cloned() {
            table.insert("action".to_string(), kind);
        }
    }
}

/// Extract device counts from the topology config.
fn device_counts(topo: &LabConfig) -> HashMap<String, usize> {
    let mut counts = HashMap::new();
    for (name, val) in &topo.device {
        let count = val
            .as_table()
            .and_then(|t| t.get("count"))
            .and_then(|v| v.as_integer())
            .unwrap_or(1) as usize;
        if count > 1 {
            counts.insert(name.clone(), count);
        }
    }
    counts
}

/// Expand steps whose device matches a counted device name.
///
/// For a device `"peer"` with `count = 3`, a step targeting `"peer"` is expanded
/// to three steps targeting `"peer-0"`, `"peer-1"`, `"peer-2"`, with id suffixed similarly.
fn expand_counted_steps(steps: Vec<Guarded>, counts: &HashMap<String, usize>) -> Vec<Guarded> {
    if counts.is_empty() {
        return steps;
    }
    let mut out = Vec::with_capacity(steps.len());
    for g in steps {
        let dev = step_device(&g.step).map(|s| s.to_string());
        if let Some(ref dev_name) = dev {
            if let Some(&n) = counts.get(dev_name) {
                for idx in 0..n {
                    let mut cloned = g.step.clone();
                    let suffix = format!("-{idx}");
                    set_step_device(&mut cloned, format!("{dev_name}{suffix}"));
                    if let Some(id) = step_id(&cloned).map(|s| s.to_string()) {
                        set_step_id(&mut cloned, format!("{id}{suffix}"));
                    }
                    rewrite_step_counted_refs(&mut cloned, idx, counts);
                    out.push(Guarded {
                        when: g.when.clone(),
                        step: cloned,
                    });
                }
                continue;
            }
        }
        // WaitFor: expand if the id matches a counted device (convention: id == device name).
        if let Step::WaitFor { ref id, .. } = g.step {
            if let Some(&n) = counts.get(id.as_str()) {
                for idx in 0..n {
                    let mut cloned = g.step.clone();
                    set_step_id(&mut cloned, format!("{id}-{idx}"));
                    out.push(Guarded {
                        when: g.when.clone(),
                        step: cloned,
                    });
                }
                continue;
            }
        }
        // Assert: expand check expressions whose LHS references a counted device.
        if let Step::Assert {
            ref check,
            ref checks,
        } = g.step
        {
            let expanded = expand_assert_checks(check, checks, counts);
            if let Some(expanded_checks) = expanded {
                out.push(Guarded {
                    when: g.when.clone(),
                    step: Step::Assert {
                        check: None,
                        checks: expanded_checks,
                    },
                });
                continue;
            }
        }
        out.push(g);
    }
    out
}

/// Expand assert check expressions that reference counted devices.
///
/// For a check like `"fetcher.size matches [0-9]+"` and a counted device `fetcher` with
/// count 3, produces: `["fetcher-0.size matches [0-9]+", "fetcher-1.size ...", "fetcher-2.size ..."]`.
/// Returns `None` if no expansion was needed.
fn expand_assert_checks(
    check: &Option<String>,
    checks: &[String],
    counts: &HashMap<String, usize>,
) -> Option<Vec<String>> {
    let mut expanded = Vec::new();
    let mut any_expanded = false;
    for expr in check.iter().chain(checks.iter()) {
        // Extract the LHS: everything before the first operator token.
        let lhs_end = expr
            .find(" == ")
            .or_else(|| expr.find(" != "))
            .or_else(|| expr.find(" contains "))
            .or_else(|| expr.find(" matches "))
            .or_else(|| expr.find(" >= "))
            .unwrap_or(expr.len());
        let lhs = expr[..lhs_end].trim();
        // Check if the LHS prefix (before the first `.`) is a counted device.
        if let Some(dot) = lhs.find('.') {
            let prefix = &lhs[..dot];
            if let Some(&n) = counts.get(prefix) {
                let prefix_dot = format!("{prefix}.");
                for idx in 0..n {
                    let new_expr = expr.replacen(&prefix_dot, &format!("{prefix}-{idx}."), 1);
                    expanded.push(new_expr);
                }
                any_expanded = true;
                continue;
            }
        }
        expanded.push(expr.clone());
    }
    if any_expanded {
        Some(expanded)
    } else {
        None
    }
}

/// Rewrite `${counted_device.capture}` → `${counted_device-{idx}.capture}` in a string.
///
/// During counted expansion, when a step for device index `idx` references captures from
/// another counted device (e.g. `${provider.endpoint_id}`), we need to rewrite those
/// references to the indexed form (e.g. `${provider-0.endpoint_id}`).
///
/// For round-robin mapping when counts differ, uses modulo: `idx % other_count`.
fn rewrite_counted_refs(s: &str, idx: usize, counts: &HashMap<String, usize>) -> String {
    let mut result = s.to_string();
    for (name, &count) in counts {
        let pattern = format!("${{{name}.");
        if result.contains(&pattern) {
            let mapped = idx % count;
            let replacement = format!("${{{name}-{mapped}.");
            result = result.replace(&pattern, &replacement);
        }
    }
    result
}

/// Rewrite counted device references in cmd and requires fields of a step.
/// Rewrite bare `name.capture` references (used in `requires`) for counted devices.
fn rewrite_counted_bare_ref(s: &str, idx: usize, counts: &HashMap<String, usize>) -> String {
    if let Some(dot) = s.find('.') {
        let prefix = &s[..dot];
        if let Some(&count) = counts.get(prefix) {
            let mapped = idx % count;
            return format!("{prefix}-{mapped}{}", &s[dot..]);
        }
    }
    s.to_string()
}

/// Rewrite capture keys in `StepResults` for counted devices.
///
/// Results keys like `"fetcher.size"` (set during template expansion) need to become
/// `"fetcher-0.size"` when the step is expanded for a counted device.
fn rewrite_results_counted_refs(
    results: &mut StepResults,
    idx: usize,
    counts: &HashMap<String, usize>,
) {
    let rewrite = |opt: &mut Option<String>| {
        if let Some(ref mut key) = opt {
            *key = rewrite_counted_bare_ref(key, idx, counts);
        }
    };
    rewrite(&mut results.duration);
    rewrite(&mut results.up_bytes);
    rewrite(&mut results.down_bytes);
    rewrite(&mut results.latency_ms);
}

fn rewrite_step_counted_refs(step: &mut Step, idx: usize, counts: &HashMap<String, usize>) {
    match step {
        Step::Run {
            cmd,
            requires,
            results,
            ..
        } => {
            for part in cmd.iter_mut() {
                *part = rewrite_counted_refs(part, idx, counts);
            }
            for req in requires.iter_mut() {
                *req = rewrite_counted_bare_ref(req, idx, counts);
            }
            if let Some(res) = results {
                rewrite_results_counted_refs(res, idx, counts);
            }
        }
        Step::Spawn {
            cmd,
            requires,
            results,
            ..
        } => {
            if let Some(cmd) = cmd {
                for part in cmd.iter_mut() {
                    *part = rewrite_counted_refs(part, idx, counts);
                }
            }
            for req in requires.iter_mut() {
                *req = rewrite_counted_bare_ref(req, idx, counts);
            }
            // Rewrite results capture keys (e.g. "fetcher.size" → "fetcher-0.size")
            if let Some(res) = results {
                rewrite_results_counted_refs(res, idx, counts);
            }
        }
        Step::GenFile { content, .. } => {
            *content = rewrite_counted_refs(content, idx, counts);
        }
        _ => {}
    }
}

fn set_step_device(step: &mut Step, device: String) {
    match step {
        Step::Run { device: d, .. } => *d = device,
        Step::Spawn { device: d, .. } => *d = Some(device),
        Step::SetLinkCondition { device: d, .. } => *d = device,
        Step::SetDefaultRoute { device: d, .. } => *d = device,
        Step::LinkDown { device: d, .. } => *d = device,
        Step::LinkUp { device: d, .. } => *d = device,
        Step::CarrierDown { device: d, .. } => *d = device,
        Step::CarrierUp { device: d, .. } => *d = device,
        Step::GenCerts { device: d, .. } => *d = Some(device),
        Step::GenFile { device: d, .. } => *d = Some(device),
        _ => {}
    }
}

fn set_step_id(step: &mut Step, id: String) {
    match step {
        Step::Run { id: i, .. } => *i = Some(id),
        Step::Spawn { id: i, .. } => *i = id,
        Step::WaitFor { id: i, .. } => *i = id,
        Step::GenCerts { id: i, .. } => *i = id,
        Step::GenFile { id: i, .. } => *i = id,
        _ => {}
    }
}

/// Expand all `StepEntry` entries (groups and templates) into a flat `Vec<Step>`.
pub(crate) fn expand_steps(
    entries: Vec<StepEntry>,
    templates: &HashMap<String, StepTemplateDef>,
    groups: &HashMap<String, StepGroupDef>,
    _sim_path: &Path,
) -> Result<Vec<Guarded>> {
    // First pass: expand groups.
    let mut flat: Vec<StepEntry> = Vec::new();
    for entry in entries {
        match entry {
            StepEntry::UseTemplate(ref use_step) if groups.contains_key(&use_step.use_name) => {
                let group = groups.get(&use_step.use_name).unwrap();
                for raw_table in &group.steps {
                    let mut table = raw_table.clone();
                    // Substitute ${group.key} tokens in all string values.
                    substitute_group_vars_in_table(&mut table, &use_step.vars).with_context(
                        || format!("substituting group vars for group '{}'", use_step.use_name),
                    )?;
                    normalize_step_table(&mut table);
                    // Group steps may themselves reference templates.
                    // Detect via presence of `use` key before converting.
                    if let Some(toml::Value::String(use_name)) = table.get("use").cloned() {
                        // This group step itself uses a template — expand it.
                        let use_step_inner = UseStep {
                            use_name: use_name.clone(),
                            vars: HashMap::new(),
                            id: table
                                .get("id")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string()),
                            device: table
                                .get("device")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string()),
                            env: HashMap::new(),
                            args: vec![],
                            requires: table
                                .get("requires")
                                .and_then(|v| v.as_array())
                                .map(|a| {
                                    a.iter()
                                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                                        .collect()
                                })
                                .unwrap_or_default(),
                            results: None,
                            timeout: None,
                            captures: HashMap::new(),
                        };
                        flat.push(StepEntry::UseTemplate(use_step_inner));
                    } else {
                        // Extract `when` before deserializing the step.
                        let when = table.remove("when").and_then(|v| match v {
                            toml::Value::String(s) => Some(s),
                            toml::Value::Boolean(b) => Some(b.to_string()),
                            _ => None,
                        });
                        let step = Step::from_table(table).with_context(|| {
                            format!("parse group step in '{}'", use_step.use_name)
                        })?;
                        flat.push(StepEntry::Concrete { when, step });
                    }
                }
            }
            other => flat.push(other),
        }
    }

    // Second pass: expand templates and extract `when` guards.
    let mut steps: Vec<Guarded> = Vec::new();
    for entry in flat {
        match entry {
            StepEntry::Concrete { when, step } => steps.push(Guarded { when, step }),
            StepEntry::UseTemplate(use_step) => {
                let tpl = templates.get(&use_step.use_name).ok_or_else(|| {
                    anyhow!(
                        "unknown template or group '{}' (checked {} templates, {} groups)",
                        use_step.use_name,
                        templates.len(),
                        0
                    )
                })?;
                let step = merge_use_step(use_step, tpl)
                    .with_context(|| format!("expanding template '{}'", tpl.name))?;
                steps.push(Guarded { when: None, step });
            }
        }
    }

    Ok(steps)
}

/// Substitute `${group.key}` tokens in all string values of a TOML table.
fn substitute_group_vars_in_table(
    table: &mut toml::value::Table,
    vars: &HashMap<String, String>,
) -> Result<()> {
    let keys: Vec<String> = table.keys().cloned().collect();
    for key in keys {
        let val = table.get_mut(&key).unwrap();
        substitute_group_vars_in_value(val, vars)?;
    }
    Ok(())
}

fn substitute_group_vars_in_value(
    val: &mut toml::Value,
    vars: &HashMap<String, String>,
) -> Result<()> {
    match val {
        toml::Value::String(s) => {
            *s = substitute_group_vars_str(s, vars)?;
        }
        toml::Value::Array(arr) => {
            for v in arr.iter_mut() {
                substitute_group_vars_in_value(v, vars)?;
            }
        }
        toml::Value::Table(tbl) => {
            substitute_group_vars_in_table(tbl, vars)?;
        }
        _ => {}
    }
    Ok(())
}

/// Replace `${group.key}` with the corresponding var value.
/// Unknown `${group.*}` keys are errors; other `${...}` tokens are left as-is.
fn substitute_group_vars_str(s: &str, vars: &HashMap<String, String>) -> Result<String> {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while !rest.is_empty() {
        if let Some(idx) = rest.find("${group.") {
            out.push_str(&rest[..idx]);
            rest = &rest[idx + 2..]; // skip "${"
            let end = rest
                .find('}')
                .ok_or_else(|| anyhow!("unclosed '{{' in {:?}", s))?;
            let key_full = &rest[..end]; // "group.key"
            rest = &rest[end + 1..];
            if let Some(var_key) = key_full.strip_prefix("group.") {
                let val = vars.get(var_key).ok_or_else(|| {
                    anyhow!(
                        "group variable '{}' not provided (available: {:?})",
                        var_key,
                        vars.keys().collect::<Vec<_>>()
                    )
                })?;
                out.push_str(val);
            } else {
                out.push_str("${");
                out.push_str(key_full);
                out.push('}');
            }
        } else {
            out.push_str(rest);
            break;
        }
    }
    Ok(out)
}

/// Merge a `UseStep` call-site onto a template's raw TOML table, then parse into `Step`.
fn merge_use_step(use_step: UseStep, template: &StepTemplateDef) -> Result<Step> {
    let mut table = template.raw.clone();

    // Apply id override.
    if let Some(id) = use_step.id {
        table.insert("id".to_string(), toml::Value::String(id));
    }
    // Apply device override.
    if let Some(device) = use_step.device {
        table.insert("device".to_string(), toml::Value::String(device));
    }
    // Apply timeout override.
    if let Some(timeout) = use_step.timeout {
        table.insert("timeout".to_string(), toml::Value::String(timeout));
    }
    // Merge env (use_step wins on collision).
    if !use_step.env.is_empty() {
        let env_tbl = table
            .entry("env".to_string())
            .or_insert_with(|| toml::Value::Table(toml::value::Table::new()));
        if let toml::Value::Table(ref mut t) = env_tbl {
            for (k, v) in use_step.env {
                t.insert(k, toml::Value::String(v));
            }
        }
    }
    // Append args to cmd.
    if !use_step.args.is_empty() {
        let cmd = table
            .entry("cmd".to_string())
            .or_insert_with(|| toml::Value::Array(vec![]));
        if let toml::Value::Array(ref mut arr) = cmd {
            for arg in use_step.args {
                arr.push(toml::Value::String(arg));
            }
        }
    }
    // Merge captures (use_step wins on collision).
    if !use_step.captures.is_empty() {
        let caps_tbl = table
            .entry("captures".to_string())
            .or_insert_with(|| toml::Value::Table(toml::value::Table::new()));
        if let toml::Value::Table(ref mut t) = caps_tbl {
            for (k, v) in use_step.captures {
                let v_toml =
                    toml::Value::try_from(v).map_err(|e| anyhow!("serialize capture spec: {e}"))?;
                t.insert(k, v_toml);
            }
        }
    }
    // Merge requires.
    if !use_step.requires.is_empty() {
        let existing = table
            .entry("requires".to_string())
            .or_insert_with(|| toml::Value::Array(vec![]));
        if let toml::Value::Array(ref mut arr) = existing {
            for r in use_step.requires {
                arr.push(toml::Value::String(r));
            }
        }
    }
    // Results: use_step overrides template.
    if let Some(results) = use_step.results {
        let mut results_tbl = toml::value::Table::new();
        if let Some(d) = results.duration {
            results_tbl.insert("duration".to_string(), toml::Value::String(d));
        }
        if let Some(u) = results.up_bytes {
            results_tbl.insert("up_bytes".to_string(), toml::Value::String(u));
        }
        if let Some(d) = results.down_bytes {
            results_tbl.insert("down_bytes".to_string(), toml::Value::String(d));
        }
        if let Some(l) = results.latency_ms {
            results_tbl.insert("latency_ms".to_string(), toml::Value::String(l));
        }
        table.insert("results".to_string(), toml::Value::Table(results_tbl));
    }
    // Rewrite `.capture_name` shorthand in results (requires step id).
    let step_id_val = table
        .get("id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    if let Some(toml::Value::Table(ref mut results_tbl)) = table.get_mut("results") {
        let keys: Vec<String> = results_tbl.keys().cloned().collect();
        for k in keys {
            if let Some(toml::Value::String(ref mut v)) = results_tbl.get_mut(&k) {
                if v.starts_with('.') && !v[1..].contains('.') {
                    if let Some(ref id) = step_id_val {
                        *v = format!("{}{}", id, v);
                    }
                }
            }
        }
    }

    normalize_step_table(&mut table);
    Step::from_table(table).with_context(|| format!("parse merged template '{}'", template.name))
}

#[cfg(test)]
mod tests {
    use std::{
        path::PathBuf,
        time::{SystemTime, UNIX_EPOCH},
    };

    use super::*;

    #[test]
    fn sim_state_and_run_sims_are_send() {
        fn assert_send<T: Send>(_: &T) {}
        fn assert_send_type<T: Send>() {}
        assert_send_type::<SimState>();
        let future = crate::run_sims(vec![], PathBuf::new(), vec![], false, None, true, None);
        assert_send(&future);
    }

    fn temp_dir(prefix: &str) -> PathBuf {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time")
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("patchbay-{prefix}-{ts}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn parse_binary_overrides_formats() {
        let parsed = parse_binary_overrides(&[
            "transfer:build:.".to_string(),
            "relay:fetch:https://example.com/relay.tar.gz".to_string(),
            "alt:path:./bin/alt".to_string(),
        ])
        .expect("parse overrides");
        assert!(matches!(
            parsed.get("transfer").expect("transfer override"),
            BinaryOverride::Build(_)
        ));
        assert!(matches!(
            parsed.get("relay").expect("relay override"),
            BinaryOverride::Fetch(_)
        ));
        assert!(matches!(
            parsed.get("alt").expect("alt override"),
            BinaryOverride::Path(_)
        ));
    }

    #[test]
    fn parse_binary_overrides_rejects_duplicate() {
        let err = parse_binary_overrides(&[
            "transfer:build:.".to_string(),
            "transfer:path:./transfer".to_string(),
        ])
        .expect_err("duplicate should fail");
        assert!(err.to_string().contains("duplicate --binary override"));
    }

    #[test]
    fn expand_sim_inputs_loads_dirs_and_deduplicates() {
        let root = temp_dir("expand-sims");
        std::fs::write(root.join("b.toml"), "x").expect("write b");
        std::fs::write(root.join("a.toml"), "x").expect("write a");
        std::fs::write(root.join("skip.txt"), "x").expect("write txt");

        let a = root.join("a.toml");
        let got = expand_sim_inputs(&[root.clone(), a.clone()]).expect("expand sims");
        assert_eq!(got, vec![a, root.join("b.toml")]);
    }

    #[test]
    fn prepare_run_root_sets_relative_latest_and_unique_suffix() {
        let root = temp_dir("prepare-run");

        let first = prepare_run_root(&root).expect("first run dir");
        let second = prepare_run_root(&root).expect("second run dir");
        assert_ne!(first, second, "second run should not reuse same dir");

        let latest = root.join("latest");
        let target = std::fs::read_link(&latest).expect("read latest symlink");
        assert!(
            !target.is_absolute(),
            "latest symlink target should be relative: {}",
            target.display()
        );
        assert_eq!(
            target,
            second
                .file_name()
                .map(PathBuf::from)
                .expect("second basename"),
            "latest should point at newest run dir"
        );
    }

    #[test]
    fn prepare_sim_dir_sets_unique_suffix() {
        let root = temp_dir("prepare-sim-dir");
        std::fs::create_dir_all(&root).expect("create root");

        let first = prepare_sim_dir(&root, "sim-a").expect("first sim dir");
        let second = prepare_sim_dir(&root, "sim-a").expect("second sim dir");
        assert_ne!(first, second, "second sim should not reuse same dir");
        assert_eq!(
            first.file_name().and_then(|s| s.to_str()),
            Some("sim-a"),
            "first sim dir name"
        );
        assert_eq!(
            second.file_name().and_then(|s| s.to_str()),
            Some("sim-a-1"),
            "second sim dir suffix"
        );
    }

    #[test]
    fn parse_step_failure_roundtrip() {
        let src = StepFailureInfo {
            index: 3,
            action: "wait-for".to_string(),
            id: Some("xfer".to_string()),
            device: Some("fetcher".to_string()),
        };
        let raw = serialize_step_failure(&src);
        let parsed = parse_step_failure(&raw).expect("parse step failure");
        assert_eq!(parsed.index, 3);
        assert_eq!(parsed.action, "wait-for");
        assert_eq!(parsed.id.as_deref(), Some("xfer"));
        assert_eq!(parsed.device.as_deref(), Some("fetcher"));
    }

    #[test]
    fn extract_failure_info_reads_step_context() {
        let err = anyhow!("root cause")
            .context("step=build-lab-network")
            .context("step-failed:index=1;action=assert;id=check;device=fetcher");
        let info = extract_failure_info(&err);
        assert_eq!(info.phase, "step");
        let step = info.step.expect("step info");
        assert_eq!(step.index, 1);
        assert_eq!(step.action, "assert");
        assert_eq!(step.id.as_deref(), Some("check"));
        assert_eq!(step.device.as_deref(), Some("fetcher"));
    }

    #[test]
    fn expand_counted_steps_expands_assert() {
        let steps = vec![Guarded {
            when: None,
            step: Step::Assert {
                check: None,
                checks: vec![
                    "fetcher.size matches [0-9]+".to_string(),
                    "other.val == ok".to_string(),
                ],
            },
        }];
        let mut counts = HashMap::new();
        counts.insert("fetcher".to_string(), 3);
        let expanded = expand_counted_steps(steps, &counts);
        assert_eq!(expanded.len(), 1);
        if let Step::Assert { check, checks } = &expanded[0].step {
            assert!(check.is_none());
            assert_eq!(checks.len(), 4); // 3 fetcher + 1 other
            assert_eq!(checks[0], "fetcher-0.size matches [0-9]+");
            assert_eq!(checks[1], "fetcher-1.size matches [0-9]+");
            assert_eq!(checks[2], "fetcher-2.size matches [0-9]+");
            assert_eq!(checks[3], "other.val == ok");
        } else {
            panic!("expected Assert step");
        }
    }

    /// `root` and `container` fail on steps that would ignore them.
    #[test]
    fn step_flags_only_on_run_and_spawn() {
        let parse = |step: &str| toml::from_str::<SimFile>(&format!("[[step]]\n{step}"));
        let ok = r#"action = "run"
device = "a"
cmd = ["true"]
container = true"#;
        assert!(parse(ok).is_ok());
        let err = parse("action = \"gen-file\"\nid = \"f\"\ncontent = \"x\"\ncontainer = true")
            .err()
            .expect("container on gen-file should fail");
        assert!(err.to_string().contains("`container`"), "{err}");
        assert!(parse("action = \"wait\"\nduration = \"1s\"\nroot = true").is_err());
    }

    #[test]
    fn expand_counted_steps_expands_device() {
        let wrap = |step| Guarded { when: None, step };
        let steps = vec![
            wrap(Step::Run {
                id: Some("ping".to_string()),
                device: "peer".to_string(),
                cmd: vec!["ping".to_string()],
                env: HashMap::new(),
                parser: crate::sim::Parser::Text,
                captures: HashMap::new(),
                requires: vec![],
                results: None,
                root: false,
                container: false,
            }),
            wrap(Step::Wait {
                duration: "1s".to_string(),
            }),
        ];
        let mut counts = HashMap::new();
        counts.insert("peer".to_string(), 3);
        let expanded = expand_counted_steps(steps, &counts);
        assert_eq!(expanded.len(), 4); // 3 run + 1 wait
        for (i, g) in expanded[..3].iter().enumerate() {
            assert_eq!(step_device(&g.step), Some(format!("peer-{i}")).as_deref());
            assert_eq!(step_id(&g.step), Some(format!("ping-{i}")).as_deref());
        }
    }

    #[test]
    fn expand_counted_steps_rewrites_capture_refs() {
        let wrap = |step| Guarded { when: None, step };
        // 2 providers, 4 fetchers — fetchers should get round-robin refs
        let steps = vec![wrap(Step::Spawn {
            id: "fetcher".to_string(),
            device: Some("fetcher".to_string()),
            cmd: Some(vec![
                "transfer".to_string(),
                "fetch".to_string(),
                "${provider.endpoint_id}".to_string(),
                "--remote-direct-address".to_string(),
                "${provider.direct_addr}".to_string(),
            ]),
            env: HashMap::new(),
            parser: crate::sim::Parser::Text,
            ready_after: None,
            captures: HashMap::new(),
            requires: vec!["provider.ready".to_string()], // bare format, no ${}
            results: None,
            root: false,
            container: false,
        })];
        let mut counts = HashMap::new();
        counts.insert("fetcher".to_string(), 4);
        counts.insert("provider".to_string(), 2);
        let expanded = expand_counted_steps(steps, &counts);
        assert_eq!(expanded.len(), 4);

        for (i, g) in expanded.iter().enumerate() {
            let provider_idx = i % 2;
            if let Step::Spawn { cmd, requires, .. } = &g.step {
                let cmd = cmd.as_ref().unwrap();
                assert_eq!(cmd[2], format!("${{provider-{provider_idx}.endpoint_id}}"));
                assert_eq!(cmd[4], format!("${{provider-{provider_idx}.direct_addr}}"));
                assert_eq!(requires[0], format!("provider-{provider_idx}.ready"));
            } else {
                panic!("expected Spawn step");
            }
        }
    }

    #[test]
    fn rewrite_counted_refs_leaves_non_counted_alone() {
        let mut counts = HashMap::new();
        counts.insert("provider".to_string(), 2);
        // Non-counted device refs should be left untouched
        let result = rewrite_counted_refs("${relay.addr}", 0, &counts);
        assert_eq!(result, "${relay.addr}");
        // Counted device refs should be rewritten
        let result = rewrite_counted_refs("${provider.endpoint_id}", 3, &counts);
        assert_eq!(result, "${provider-1.endpoint_id}"); // 3 % 2 = 1
    }

    /// Sim with a short timeout and a spawn+wait-for that never completes.
    /// Verifies that the deadline triggers and the sim aborts promptly.
    #[tokio::test(flavor = "current_thread")]
    async fn sim_timeout_aborts_stuck_sim() {
        let root = std::env::temp_dir().join(format!(
            "patchbay-timeout-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("time")
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).expect("create temp dir");
        let sim_toml = r#"
[sim]
name = "timeout-test"

[[router]]
name = "r1"

[device.node.eth0]
gateway = "r1"

[[step]]
action = "spawn"
id     = "sleeper"
device = "node"
cmd    = ["sleep", "3600"]

[[step]]
action  = "wait-for"
id      = "sleeper"
timeout = "3600s"
"#;
        let sim_path = root.join("timeout-test.toml");
        std::fs::write(&sim_path, sim_toml).expect("write sim");

        let start = std::time::Instant::now();
        let result = run_sims(
            vec![sim_path],
            root.clone(),
            vec![],
            false,
            None,
            true,                         // no_build
            Some(Duration::from_secs(3)), // 3s timeout
        )
        .await;
        let elapsed = start.elapsed();

        // Should fail due to timeout.
        assert!(result.is_err(), "expected timeout error, got Ok");
        // Should complete within a reasonable time (well under the 3600s wait).
        assert!(
            elapsed < Duration::from_secs(15),
            "timeout took too long: {elapsed:?}"
        );
    }
}
