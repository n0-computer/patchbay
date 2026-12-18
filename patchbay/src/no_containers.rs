//! Stand-ins for the crate-internal container API without the `containers` feature.

use anyhow::{ensure, Result};

use crate::{DeviceBuilder, NodeId};

/// Stands in for the `container` table of a device.
#[derive(Clone, Debug)]
pub(crate) enum ContainerConfig {}

impl ContainerConfig {
    /// Fails if the device has a `container` table, because those need the `containers` feature.
    pub(crate) fn from_device_table(dev_name: &str, table: &toml::Table) -> Result<Option<Self>> {
        ensure!(
            !table.contains_key("container"),
            "device '{dev_name}' has a container table, but patchbay was built without the \
             `containers` feature"
        );
        Ok(None)
    }

    /// Never runs, because the type has no values.
    pub(crate) async fn build(&self, _name: &str, _device: DeviceBuilder) -> Result<()> {
        match *self {}
    }
}

/// An always empty stand-in for the container registry of a lab.
#[derive(Default)]
pub(crate) struct ContainerRegistry;

impl ContainerRegistry {
    /// Returns false, because a lab has no containers.
    pub(crate) fn has_device(&self, _id: NodeId) -> bool {
        false
    }

    /// Does nothing, because a lab has no containers.
    pub(crate) fn remove_all(&self) {}

    /// Does nothing, because a lab has no containers.
    pub(crate) fn remove_for_device(&self, _id: NodeId) {}
}
