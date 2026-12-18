//! Steps that run their command inside a device's container.

use std::process::{ChildStderr, ChildStdout, ExitStatus, Stdio};

use anyhow::{anyhow, Context, Result};
use patchbay::{ContainerChildSync, Device, Lab};

use crate::sim::steps::StepChild;

/// A process inside a container of the device.
impl StepChild for ContainerChildSync {
    fn take_output(&mut self) -> Result<(ChildStdout, ChildStderr)> {
        let stdout = self.stdout.take().context("take stdout")?;
        let stderr = self.stderr.take().context("take stderr")?;
        Ok((stdout, stderr))
    }

    fn try_wait(&mut self) -> Result<Option<ExitStatus>> {
        ContainerChildSync::try_wait(self)
    }

    fn wait(&mut self) -> Result<ExitStatus> {
        ContainerChildSync::wait(self)
    }

    fn kill(&mut self) -> Result<()> {
        ContainerChildSync::kill(self)
    }
}

/// Spawns `program` in the container of `device`, as uid 0 if `root` is set.
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn(
    lab: &Lab,
    device: &Device,
    root: bool,
    program: &str,
    args: &[String],
    env: Vec<(String, String)>,
    stdout: Stdio,
    stderr: Stdio,
) -> Result<Box<dyn StepChild>> {
    let name = device.name();
    let container = lab
        .container_by_name(name)
        .filter(|container| container.id() == device.id())
        .ok_or_else(|| anyhow!("device '{name}' has no container"))?;
    let mut cmd = container
        .command(program)
        .args(args.iter().cloned())
        .envs(env)
        .stdout(stdout)
        .stderr(stderr);
    if root {
        cmd = cmd.user("0");
    }
    Ok(Box::new(cmd.spawn_sync()?))
}
