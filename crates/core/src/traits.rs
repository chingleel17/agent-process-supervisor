//! 由 registry、平台 backend、程序觀測與 surface 實作的注入介面。

use crate::error::CoreError;
use crate::evidence::ProcessEvidence;
use crate::types::{
    BoundaryQuality, BoundaryReference, ExecutionDomain, ProcessIdentity, ProcessStatus,
    ScopeRecord, ScopeSummary, ServiceKey,
};

/// 平台 backend 僅接受具備明確識別的停止目標，不以 PID 或 port 猜測。
pub trait ProcessBackend {
    fn spawn(&self, request: &SpawnRequest) -> Result<SpawnedProcess, CoreError>;
    fn inspect(
        &self,
        boundary: &BoundaryReference,
        identity: &ProcessIdentity,
    ) -> Result<ProcessStatus, CoreError>;
    /// 實作須在停止前重新核對程序身分與邊界。
    fn terminate(
        &self,
        boundary: &BoundaryReference,
        identity: &ProcessIdentity,
    ) -> Result<(), CoreError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnRequest {
    pub service_key: ServiceKey,
    pub argv: Vec<String>,
    pub cwd: String,
    /// 該次啟動專屬的日誌檔路徑，stdout／stderr 直接寫入。
    pub log_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnedProcess {
    pub identity: ProcessIdentity,
    pub boundary: BoundaryReference,
    pub boundary_quality: BoundaryQuality,
}

/// 後續的持久化實作可依鍵查詢及寫入 scope。
pub trait Registry {
    fn get(&self, key: &ServiceKey) -> Result<Option<ScopeSummary>, CoreError>;
    /// 更新既有 scope 的狀態；新建 scope 必須使用 `create`。
    fn save(&self, scope: &ScopeSummary) -> Result<(), CoreError>;
    /// 以完整欄位新建 scope。
    fn create(&self, record: &ScopeRecord) -> Result<(), CoreError>;
}

/// 後續的作業系統觀測實作應以 domain 與 PID 查詢程序身分。
pub trait ProcessObserver {
    fn inspect(
        &self,
        domain: &ExecutionDomain,
        pid: u32,
    ) -> Result<Option<ProcessIdentity>, CoreError>;
    /// 回傳完整證據；不可讀的欄位以缺失原因表示。
    fn observe(&self, domain: &ExecutionDomain, pid: u32) -> ProcessEvidence;
}
