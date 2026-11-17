//! managed surface provider：程序生命週期委派給注入的 backend。

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;

use agent_proc_core::surface::{
    HostSurfaceProvider, OutputLimits, OutputSnapshot, SurfaceAvailability, SurfaceKind,
    SurfaceReference, SurfaceSpawn,
};
use agent_proc_core::{
    BoundaryReference, CoreError, ErrorCode, ProcessBackend, ProcessIdentity, ProcessStatus,
    SpawnRequest,
};

/// 即使呼叫端要求更多，單次讀取仍受固定上限保護。
pub const MAX_OUTPUT_BYTES: usize = 64 * 1024;
pub const MAX_OUTPUT_LINES: usize = 1000;

pub struct ManagedSurface<B: ProcessBackend + ?Sized> {
    backend: Arc<B>,
}

impl<B: ProcessBackend + ?Sized> ManagedSurface<B> {
    pub fn new(backend: Arc<B>) -> Self {
        Self { backend }
    }
}

impl<B: ProcessBackend + ?Sized> HostSurfaceProvider for ManagedSurface<B> {
    fn availability(&self) -> Result<SurfaceAvailability, CoreError> {
        Ok(SurfaceAvailability {
            available: true,
            reason: None,
        })
    }

    fn spawn(&self, request: &SpawnRequest) -> Result<SurfaceSpawn, CoreError> {
        let process = self.backend.spawn(request)?;
        let surface = SurfaceReference {
            kind: SurfaceKind::Managed,
            workspace_id: None,
            pane_id: None,
            boundary_quality: process.boundary_quality,
            ..SurfaceReference::default()
        };
        Ok(SurfaceSpawn { process, surface })
    }

    fn read_output(
        &self,
        request: &SpawnRequest,
        limits: OutputLimits,
    ) -> Result<OutputSnapshot, CoreError> {
        if limits.max_bytes == 0 || limits.max_lines == 0 {
            return Ok(OutputSnapshot {
                text: String::new(),
                truncated: false,
            });
        }
        let max_bytes = limits.max_bytes.min(MAX_OUTPUT_BYTES);
        let max_lines = limits.max_lines.min(MAX_OUTPUT_LINES);
        let mut file = File::open(&request.log_path).map_err(log_error)?;
        let length = file.metadata().map_err(log_error)?.len();
        let start = length.saturating_sub(max_bytes as u64);
        file.seek(SeekFrom::Start(start)).map_err(log_error)?;
        let mut bytes = Vec::with_capacity(max_bytes.min(length as usize));
        file.take(max_bytes as u64)
            .read_to_end(&mut bytes)
            .map_err(log_error)?;
        let decoded = String::from_utf8_lossy(&bytes);
        let text = decoded.as_ref();
        let breaks_to_skip = if text.ends_with('\n') {
            max_lines
        } else {
            max_lines - 1
        };
        let line_start = text
            .rmatch_indices('\n')
            .nth(breaks_to_skip)
            .map_or(0, |(index, _)| index + 1);
        let byte_start = text.len().saturating_sub(max_bytes);
        let mut output_start = line_start.max(byte_start);
        while !text.is_char_boundary(output_start) {
            output_start += 1;
        }
        Ok(OutputSnapshot {
            text: text[output_start..].to_owned(),
            truncated: start > 0 || output_start > 0,
        })
    }

    fn liveness(
        &self,
        boundary: &BoundaryReference,
        identity: &ProcessIdentity,
    ) -> Result<ProcessStatus, CoreError> {
        self.backend.inspect(boundary, identity)
    }

    fn terminate(
        &self,
        boundary: &BoundaryReference,
        identity: &ProcessIdentity,
    ) -> Result<(), CoreError> {
        self.backend.terminate(boundary, identity)
    }
}

fn log_error(error: std::io::Error) -> CoreError {
    CoreError {
        code: ErrorCode::SurfaceUnreachable,
        message: error.to_string(),
    }
}
