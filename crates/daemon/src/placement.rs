//! 啟動落點決策；正式 Herdr provider 尚未具備服務生命週期能力。

use std::sync::Arc;

use agent_proc_core::protocol::{EnsureRequest, SurfacePreference};
use agent_proc_core::surface::{
    HostSurfaceProvider, OutputLimits, OutputSnapshot, SurfaceAvailability, SurfaceKind,
    SurfaceSpawn,
};
use agent_proc_core::traits::SpawnRequest;
use agent_proc_core::types::{BoundaryReference, ProcessIdentity, ProcessStatus};
use agent_proc_core::{CoreError, ErrorCode};

const CI_FALLBACK: &str = "ci_policy：CI 環境預設使用 managed surface";
const PROVIDER_NOT_READY: &str = "provider_not_ready：Herdr adapter 尚未具備完整服務管理能力";
const PROVIDER_UNAVAILABLE: &str = "provider_unavailable：Herdr provider 無法使用";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placement {
    pub kind: SurfaceKind,
    pub fallback_reason: Option<String>,
}

pub struct PlacementEngine {
    herdr: Arc<dyn HostSurfaceProvider + Send + Sync>,
}

impl Default for PlacementEngine {
    fn default() -> Self {
        Self::new(Arc::new(UnavailableHerdr))
    }
}

impl PlacementEngine {
    pub fn new(herdr: Arc<dyn HostSurfaceProvider + Send + Sync>) -> Self {
        Self { herdr }
    }

    pub fn select(&self, request: &EnsureRequest) -> Result<Placement, CoreError> {
        match request.surface {
            SurfacePreference::Managed => Ok(Placement {
                kind: SurfaceKind::Managed,
                fallback_reason: None,
            }),
            SurfacePreference::Auto if request.ci => Ok(Placement {
                kind: SurfaceKind::Managed,
                fallback_reason: Some(CI_FALLBACK.into()),
            }),
            preference => match self.herdr.availability() {
                Ok(SurfaceAvailability {
                    available: true, ..
                }) => Ok(Placement {
                    kind: SurfaceKind::Herdr,
                    fallback_reason: None,
                }),
                result => {
                    let reason = if result.is_err() {
                        PROVIDER_UNAVAILABLE
                    } else {
                        PROVIDER_NOT_READY
                    };
                    if preference == SurfacePreference::Herdr {
                        Err(CoreError {
                            code: ErrorCode::SurfaceUnavailable,
                            message: reason.into(),
                        })
                    } else {
                        Ok(Placement {
                            kind: SurfaceKind::Managed,
                            fallback_reason: Some(reason.into()),
                        })
                    }
                }
            },
        }
    }

    pub fn spawn_herdr(&self, request: &SpawnRequest) -> Result<SurfaceSpawn, CoreError> {
        let spawned = self.herdr.spawn(request)?;
        if spawned.surface.kind != SurfaceKind::Herdr {
            return Err(CoreError {
                code: ErrorCode::SurfaceUnavailable,
                message: "Herdr provider 回傳不相符的 surface".into(),
            });
        }
        Ok(spawned)
    }

    pub fn terminate_herdr(
        &self,
        boundary: &BoundaryReference,
        identity: &ProcessIdentity,
    ) -> Result<(), CoreError> {
        self.herdr.terminate(boundary, identity)
    }
}

/// 6.4–6.7 整合驗收前，正式 provider 不得宣稱 available。
pub struct UnavailableHerdr;

impl HostSurfaceProvider for UnavailableHerdr {
    fn availability(&self) -> Result<SurfaceAvailability, CoreError> {
        Ok(SurfaceAvailability {
            available: false,
            reason: Some(PROVIDER_NOT_READY.into()),
        })
    }

    fn spawn(&self, _: &SpawnRequest) -> Result<SurfaceSpawn, CoreError> {
        Err(unavailable())
    }

    fn read_output(&self, _: &SpawnRequest, _: OutputLimits) -> Result<OutputSnapshot, CoreError> {
        Err(unavailable())
    }

    fn liveness(
        &self,
        _: &BoundaryReference,
        _: &ProcessIdentity,
    ) -> Result<ProcessStatus, CoreError> {
        Err(unavailable())
    }

    fn terminate(&self, _: &BoundaryReference, _: &ProcessIdentity) -> Result<(), CoreError> {
        Err(unavailable())
    }
}

fn unavailable() -> CoreError {
    CoreError {
        code: ErrorCode::SurfaceUnavailable,
        message: PROVIDER_NOT_READY.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn production_provider_is_unavailable_even_without_probe() {
        let availability = UnavailableHerdr.availability().unwrap();
        assert!(!availability.available);
        assert!(
            availability
                .reason
                .unwrap()
                .starts_with("provider_not_ready")
        );
    }
}
