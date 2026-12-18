// SPDX-License-Identifier: Apache-2.0

//! Device the ONNX Runtime sessions of the process run on.
//!
//! The device is a property of the **process**, like the ONNX Runtime
//! environment it extends: `[encoder].device` of `crible.toml` chooses it once,
//! at startup, before any session exists (ADR-0162, decision 5). Every session
//! this crate opens afterwards goes through the same constructor, so the encoder of
//! the queries, the encoder of the online documents and the reranker always run
//! on the same device.
//!
//! [`Device::Cuda`] exists only in a binary built with the `cuda` feature: it
//! registers the CUDA Plugin EP named by `CRIBLE_CUDA_EP_PATH` into the
//! environment, then appends its first CUDA device to every session. Any fault
//! on that path stops the caller; there is no silent fallback to the CPU
//! (ADR-0162, decision 5). ONNX Runtime still runs on the CPU the few operators
//! the plugin does not implement, which is its normal partitioning (ADR-0163,
//! decision 1).

use std::path::Path;
use std::sync::OnceLock;

use crible_core::error::{CribleError, ErrorCode};
use ort::session::Session;

use crate::model::environment;

/// Device of the sessions of the process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Device {
    /// The CPU execution provider of ONNX Runtime, the default.
    #[default]
    Cpu,
    /// The first CUDA device of the CUDA Plugin EP (ADR-0162).
    Cuda,
}

impl Device {
    /// Wire name of `[encoder].device`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cpu => "cpu",
            Self::Cuda => "cuda",
        }
    }

    /// Parses the wire name of `[encoder].device`.
    ///
    /// # Errors
    ///
    /// [`ErrorCode::InvalidRequest`] for a name other than `cpu` and `cuda`.
    pub fn parse(name: &str) -> Result<Self, CribleError> {
        match name {
            "cpu" => Ok(Self::Cpu),
            "cuda" => Ok(Self::Cuda),
            other => Err(invalid(format!(
                "unknown device '{other}'; expected 'cpu' or 'cuda'"
            ))),
        }
    }
}

/// Whether this binary was built with the `cuda` feature (ADR-0162, decision 4).
#[must_use]
pub const fn cuda_built() -> bool {
    cfg!(feature = "cuda")
}

/// Variable that names the CUDA Plugin EP library (ADR-0162, decision 5).
pub const CUDA_EP_PATH_VARIABLE: &str = "CRIBLE_CUDA_EP_PATH";

/// Name the CUDA Plugin EP registers its devices under.
#[cfg(feature = "cuda")]
const CUDA_EP_NAME: &str = "CUDAExecutionProvider";

/// Default of `[encoder].cuda_memory_kept_mib` (ADR-0169, decision 2).
///
/// The benches of 2026-12-18 on the DGX Spark, after a load of 1 117
/// passages: with 6 GiB kept, the process holds 6.2 GiB of GPU memory and the
/// first encoding of a hybrid query takes 11 ms, as with the 1.2.0 arena,
/// which held 14.5 GiB and grew to 19.7 GiB. With 4 GiB kept, the weights and
/// the working memory no longer fit under the threshold: the pool gives back
/// and asks again at every run, and the same query takes 47 ms. With 2 GiB,
/// the rerank p50 also rises by 23 %.
pub const DEFAULT_CUDA_MEMORY_KEPT_MIB: u64 = 6_144;

/// Largest `[encoder].cuda_memory_kept_mib`, 1 TiB: far above any GPU, and low
/// enough for its bytes to fit a `u64`.
pub const MAX_CUDA_MEMORY_KEPT_MIB: u64 = 1_048_576;

static DEVICE: OnceLock<Device> = OnceLock::new();

/// Memory the CUDA pool of a session keeps after a run, in MiB (ADR-0169).
static CUDA_MEMORY_KEPT_MIB: OnceLock<u64> = OnceLock::new();

/// Chooses the device of every session the process opens from now on.
///
/// The first call wins. A second call with the same device is accepted; a
/// second call with another device is refused, since sessions may already run
/// on the first one.
///
/// # Errors
///
/// [`ErrorCode::InvalidRequest`] when [`Device::Cuda`] is asked of a binary
/// built without the `cuda` feature, when another device or another
/// `cuda_memory_kept_mib` was already chosen, or when `cuda_memory_kept_mib`
/// exceeds [`MAX_CUDA_MEMORY_KEPT_MIB`].
pub fn select_device(device: Device, cuda_memory_kept_mib: u64) -> Result<(), CribleError> {
    if device == Device::Cuda && !cuda_built() {
        return Err(invalid(
            "[encoder].device = \"cuda\" needs a binary built with the cuda feature, which is \
             the one of the CUDA image (ADR-0162); this binary runs on the CPU only",
        ));
    }
    if cuda_memory_kept_mib > MAX_CUDA_MEMORY_KEPT_MIB {
        return Err(invalid(format!(
            "[encoder].cuda_memory_kept_mib must be between 0 and {MAX_CUDA_MEMORY_KEPT_MIB}, got \
             {cuda_memory_kept_mib}"
        )));
    }
    let chosen = *DEVICE.get_or_init(|| device);
    if chosen != device {
        return Err(invalid(format!(
            "the device of the process is already '{}', it cannot become '{}'",
            chosen.as_str(),
            device.as_str()
        )));
    }
    let kept = *CUDA_MEMORY_KEPT_MIB.get_or_init(|| cuda_memory_kept_mib);
    if kept != cuda_memory_kept_mib {
        return Err(invalid(format!(
            "the CUDA memory kept by the process is already {kept} MiB, it cannot become \
             {cuda_memory_kept_mib} MiB"
        )));
    }
    // ADR-0162, decision 5: a missing plugin, a failed registration or the
    // absence of a CUDA device stops the startup, not the first model load.
    if device == Device::Cuda {
        probe_cuda()?;
    }
    Ok(())
}

/// Registers the CUDA Plugin EP and checks that it exposes a CUDA device.
#[cfg(feature = "cuda")]
fn probe_cuda() -> Result<(), CribleError> {
    let environment = environment()?;
    register_cuda_plugin(environment)?;
    cuda_device(environment).map(|_| ())
}

#[cfg(not(feature = "cuda"))]
fn probe_cuda() -> Result<(), CribleError> {
    Err(invalid(
        "this binary was built without the cuda feature and cannot use a CUDA device",
    ))
}

/// First device of the CUDA Plugin EP in `environment`.
#[cfg(feature = "cuda")]
fn cuda_device(
    environment: &ort::environment::Environment,
) -> Result<ort::device::Device<'_>, CribleError> {
    environment
        .devices()
        .find(|device| device.ep().is_ok_and(|name| name == CUDA_EP_NAME))
        .ok_or_else(|| {
            internal(
                "the CUDA Plugin EP is registered but exposes no CUDA device; the container must \
                 see the GPU (docker run --gpus all)",
            )
        })
}

/// Device of the sessions of the process: the one [`select_device`] chose, or
/// [`Device::Cpu`].
#[must_use]
pub fn current_device() -> Device {
    DEVICE.get().copied().unwrap_or_default()
}

/// Opens a session on the graph at `path`, on the device of the process.
///
/// # Errors
///
/// [`ErrorCode::Internal`] when ONNX Runtime cannot be loaded, the CUDA Plugin
/// EP cannot be registered or exposes no CUDA device, or the graph cannot be
/// loaded.
pub(crate) fn new_session(path: &Path) -> Result<Session, CribleError> {
    let environment = environment()?;
    let builder = Session::builder(environment).map_err(|error| {
        internal(format!(
            "cannot create a session for {}: {error}",
            path.display()
        ))
    })?;
    let mut builder = match current_device() {
        Device::Cpu => builder,
        Device::Cuda => with_cuda(builder, environment, path)?,
    };
    builder.commit_from_file(path).map_err(|error| {
        internal(format!(
            "cannot load the ONNX graph {}: {error}",
            path.display()
        ))
    })
}

/// Appends the first CUDA device of the plugin to `builder`.
#[cfg(feature = "cuda")]
fn with_cuda(
    builder: ort::session::builder::SessionBuilder,
    environment: &ort::environment::Environment,
    path: &Path,
) -> Result<ort::session::builder::SessionBuilder, CribleError> {
    register_cuda_plugin(environment)?;
    let device = cuda_device(environment)?;
    let options = cuda_options(
        CUDA_MEMORY_KEPT_MIB
            .get()
            .copied()
            .unwrap_or(DEFAULT_CUDA_MEMORY_KEPT_MIB),
    );
    builder
        .with_devices([device], Some(&options))
        .map_err(|error| {
            internal(format!(
                "cannot append the CUDA device to the session of {}: {error}",
                path.display()
            ))
        })
}

/// Options of every CUDA session (ADR-0169, which replaces the arena option of
/// ADR-0163).
///
/// The plugin allocates from a CUDA memory pool (`cudaMallocAsync`) instead of
/// its default arena, which doubles its chunks and never gives memory back: the
/// arena of 1.2.0 grew from 4.3 to 19.7 GiB on a shared GPU (ticket 08 of
/// the client project). After each run, the pool gives back to the driver what it holds
/// above `kept_mib`. The plugin reads its arena options under the `arena.`
/// prefix; the `arena_extend_strategy` key that 1.2.0 passed was not one of
/// them, and was ignored.
#[cfg(feature = "cuda")]
fn cuda_options(kept_mib: u64) -> Vec<(String, String)> {
    let kept_bytes = kept_mib.saturating_mul(1_048_576);
    vec![
        (
            format!("{CUDA_EP_NAME}.arena.use_cuda_mempool"),
            "1".to_owned(),
        ),
        (
            format!("{CUDA_EP_NAME}.arena.cuda_mempool_release_threshold"),
            kept_bytes.to_string(),
        ),
    ]
}

/// Without the `cuda` feature, [`select_device`] never lets [`Device::Cuda`]
/// through: this path only reports the impossibility.
#[cfg(not(feature = "cuda"))]
fn with_cuda(
    _builder: ort::session::builder::SessionBuilder,
    _environment: &ort::environment::Environment,
    path: &Path,
) -> Result<ort::session::builder::SessionBuilder, CribleError> {
    Err(internal(format!(
        "this binary was built without the cuda feature and cannot open {} on CUDA",
        path.display()
    )))
}

/// Registers the CUDA Plugin EP once per process.
///
/// The outcome is kept: a registration that failed fails every later session
/// with the same message, instead of retrying a library that cannot load.
#[cfg(feature = "cuda")]
fn register_cuda_plugin(environment: &ort::environment::Environment) -> Result<(), CribleError> {
    static REGISTERED: OnceLock<Result<(), String>> = OnceLock::new();
    REGISTERED
        .get_or_init(|| {
            let raw = std::env::var(CUDA_EP_PATH_VARIABLE).map_err(|_| {
                format!(
                    "{CUDA_EP_PATH_VARIABLE} is not set; it must name \
                     libonnxruntime_providers_cuda.so of the CUDA Plugin EP (ADR-0162)"
                )
            })?;
            let path = std::path::PathBuf::from(&raw);
            if !path.is_file() {
                return Err(format!(
                    "{CUDA_EP_PATH_VARIABLE} names {raw}, which is not a file"
                ));
            }
            environment
                .register_ep_library(CUDA_EP_NAME, &path)
                .map_err(|error| format!("cannot register the CUDA Plugin EP {raw}: {error}"))
        })
        .clone()
        .map_err(internal)
}

fn invalid(message: impl Into<String>) -> CribleError {
    CribleError::new(ErrorCode::InvalidRequest, message)
}

fn internal(message: impl Into<String>) -> CribleError {
    CribleError::new(ErrorCode::Internal, message)
}

#[cfg(test)]
mod tests {
    use super::{Device, MAX_CUDA_MEMORY_KEPT_MIB, cuda_built, select_device};

    #[test]
    fn device_names_round_trip() {
        for device in [Device::Cpu, Device::Cuda] {
            assert_eq!(
                Device::parse(device.as_str()).expect("a wire name parses"),
                device
            );
        }
        let failure = Device::parse("gpu").expect_err("an unknown device is refused");
        assert!(failure.message().contains("expected 'cpu' or 'cuda'"));
    }

    #[test]
    fn the_default_device_is_the_cpu() {
        assert_eq!(Device::default(), Device::Cpu);
    }

    #[test]
    fn the_cuda_feature_is_reported() {
        assert_eq!(cuda_built(), cfg!(feature = "cuda"));
    }

    #[test]
    fn a_kept_memory_above_one_tebibyte_is_refused() {
        // ADR-0169, decision 2: the bound is checked before anything is chosen,
        // so this refusal leaves the device of the test process free.
        let failure = select_device(Device::Cpu, MAX_CUDA_MEMORY_KEPT_MIB + 1)
            .expect_err("the bound is enforced");
        assert!(
            failure.message().contains("cuda_memory_kept_mib"),
            "{}",
            failure.message()
        );
    }

    #[cfg(feature = "cuda")]
    #[test]
    fn the_cuda_sessions_use_the_pool_and_keep_the_configured_memory() {
        // ADR-0169, decision 1: the `arena.` keys the plugin reads, never the
        // `arena_extend_strategy` of 1.2.0, which it ignored.
        assert_eq!(
            super::cuda_options(4_096),
            [
                (
                    "CUDAExecutionProvider.arena.use_cuda_mempool".to_owned(),
                    "1".to_owned()
                ),
                (
                    "CUDAExecutionProvider.arena.cuda_mempool_release_threshold".to_owned(),
                    "4294967296".to_owned()
                ),
            ]
        );
        assert_eq!(super::cuda_options(0)[1].1, "0");
    }
}
