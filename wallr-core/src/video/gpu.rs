use crate::video::error::{VideoError, VideoResult};
use std::fmt;

pub use wallr_common::types::GpuSelection;

/// flattened copy of wgpu's adapter info. holding plain data (instead of the
/// adapter) makes it easy to log and to match `GpuSelection` against.
#[derive(Debug, Clone)]
pub struct AdapterInfo {
    pub name: String,
    pub backend: wgpu::Backend,
    pub device_type: wgpu::DeviceType,
    pub driver: String,
    pub driver_info: String,
}

impl AdapterInfo {
    // these two are what `GpuSelection::Integrated`/`Discrete` match on.
    pub fn is_integrated(&self) -> bool {
        self.device_type == wgpu::DeviceType::IntegratedGpu
    }

    pub fn is_discrete(&self) -> bool {
        self.device_type == wgpu::DeviceType::DiscreteGpu
    }
}

impl fmt::Display for AdapterInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} ({:?}, {:?}) - {}",
            self.name, self.device_type, self.backend, self.driver
        )
    }
}

// keeps each adapter next to its info so selection can return the adapter
// without enumerating a second time.
async fn enumerate_adapters(instance: &wgpu::Instance) -> Vec<(wgpu::Adapter, AdapterInfo)> {
    let mut adapters = Vec::new();
    for adapter in instance.enumerate_adapters(wgpu::Backends::all()).await {
        let info = adapter.get_info();
        adapters.push((
            adapter,
            AdapterInfo {
                name: info.name,
                backend: info.backend,
                device_type: info.device_type,
                driver: info.driver,
                driver_info: info.driver_info,
            },
        ));
    }
    adapters
}

/// lists every adapter we can see, logging them - this is what the gpu
/// diagnostics output is built from.
pub async fn detect_adapters(instance: &wgpu::Instance) -> Vec<AdapterInfo> {
    let adapters = enumerate_adapters(instance).await;
    let infos: Vec<AdapterInfo> = adapters.into_iter().map(|(_, info)| info).collect();
    tracing::info!("Detected {} GPU adapter(s)", infos.len());
    for (i, a) in infos.iter().enumerate() {
        tracing::info!("  [{}] {}", i, a);
    }
    infos
}

/// picks an adapter according to `preferred_gpu`. auto prefers an integrated
/// gpu (i assume to keep the discrete card asleep) and falls back to whatever
/// comes first.
pub async fn select_adapter(
    instance: &wgpu::Instance,
    preference: &GpuSelection,
) -> VideoResult<wgpu::Adapter> {
    let adapters = enumerate_adapters(instance).await;
    if adapters.is_empty() {
        return Err(VideoError::AdapterNotFound(
            "No GPU adapters detected".to_string(),
        ));
    }

    let selected = match preference {
        GpuSelection::Auto => adapters
            .iter()
            .find(|(_, info)| info.is_integrated())
            .or_else(|| adapters.first()),
        GpuSelection::Integrated => adapters.iter().find(|(_, info)| info.is_integrated()),
        GpuSelection::Discrete => adapters.iter().find(|(_, info)| info.is_discrete()),
        GpuSelection::Named(name) => {
            // case-insensitive substring, so "nvidia" still matches
            // "NVIDIA GeForce RTX 4070".
            let requested = name.to_ascii_lowercase();
            adapters
                .iter()
                .find(|(_, info)| info.name.to_ascii_lowercase().contains(&requested))
        }
    };

    let selected = selected.ok_or_else(|| {
        VideoError::AdapterNotFound(format!("No adapter matching preference: {}", preference))
    })?;

    tracing::info!("Selected GPU adapter: {}", selected.1);
    Ok(selected.0.clone())
}

/// multi-line dump of one adapter's details, for the info/doctor output.
pub fn adapter_diagnostics(adapter: &wgpu::Adapter) -> String {
    let info = adapter.get_info();
    format!(
        "GPU: {} ({:?})\nBackend: {:?}\nDriver: {}\nDriver Info: {}",
        info.name, info.device_type, info.backend, info.driver, info.driver_info
    )
}
