//! 由 registry、平台 backend、程序觀測與 surface 實作的注入介面。

use crate::error::CoreError;
use crate::evidence::ProcessEvidence;
use crate::types::{
    BoundaryQuality, BoundaryReference, ExecutionDomain, HerdrPending, ProcessIdentity,
    ProcessStatus, ProjectId, ScopeEvent, ScopeId, ScopeLaunch, ScopeRecord, ScopeSummary,
    ServiceKey,
};

/// 平台 backend 僅接受具備明確識別的停止目標，不以 PID 或 port 猜測。
pub trait ProcessBackend {
    fn spawn(&self, request: &SpawnRequest) -> Result<SpawnedProcess, CoreError>;
    fn inspect(
        &self,
        boundary: &BoundaryReference,
        identity: &ProcessIdentity,
    ) -> Result<ProcessStatus, CoreError>;
    /// 回傳邊界內目前已驗證身分的程序；不支援盤點的 backend 僅回傳 root。
    fn members(
        &self,
        boundary: &BoundaryReference,
        identity: &ProcessIdentity,
    ) -> Result<Vec<ProcessIdentity>, CoreError> {
        let _ = boundary;
        Ok(vec![identity.clone()])
    }
    /// 即時驗證停止權；預設拒絕，不以可觀測或快取的 boundary quality 代替授權。
    fn validate_stop(
        &self,
        boundary: &BoundaryReference,
        identity: &ProcessIdentity,
    ) -> Result<(), CoreError> {
        let _ = (boundary, identity);
        Err(CoreError {
            code: crate::error::ErrorCode::PolicyDenied,
            message: "此 backend 尚未提供停止授權驗證".into(),
        })
    }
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
    /// 必須從後端實際交給子程序的日誌控制代碼取證。
    pub log_file_id: Option<String>,
}

/// 後續的持久化實作可依鍵查詢及寫入 scope。
pub trait Registry {
    fn get(&self, key: &ServiceKey) -> Result<Option<ScopeSummary>, CoreError>;
    /// 更新既有 scope 的狀態；新建 scope 必須使用 `create`。
    fn save(&self, scope: &ScopeSummary) -> Result<(), CoreError>;
    /// 以完整欄位新建 scope。
    fn create(&self, record: &ScopeRecord) -> Result<(), CoreError>;

    /// 依 ServiceKey 取得存活優先的完整記錄。
    fn get_record(&self, key: &ServiceKey) -> Result<Option<ScopeRecord>, CoreError> {
        let _ = key;
        Err(unsupported("get_record"))
    }

    /// 依 scope_id 取得完整記錄。
    fn find(&self, scope_id: &ScopeId) -> Result<Option<ScopeRecord>, CoreError> {
        let _ = scope_id;
        Err(unsupported("find"))
    }

    /// 列出 scope；`project` 為 `None` 時列出全部已知專案。
    /// 同一 ServiceKey 的紀錄依建立順序排列，最早建立者在前。
    fn list(&self, project: Option<&ProjectId>) -> Result<Vec<ScopeSummary>, CoreError> {
        let _ = project;
        Err(unsupported("list"))
    }

    /// 保存啟動補充資料（已遮罩的 argv、cwd、日誌路徑、surface）。
    fn save_launch(&self, launch: &ScopeLaunch) -> Result<(), CoreError> {
        let _ = launch;
        Err(unsupported("save_launch"))
    }

    fn get_launch(&self, scope_id: &ScopeId) -> Result<Option<ScopeLaunch>, CoreError> {
        let _ = scope_id;
        Err(unsupported("get_launch"))
    }

    /// 追加稽核或診斷事件。
    fn append_event(&self, event: &ScopeEvent) -> Result<(), CoreError> {
        let _ = event;
        Err(unsupported("append_event"))
    }

    /// scope、launch 與同鍵 reservation 必須在同一交易內持久化。
    fn reserve_herdr(
        &self,
        record: &ScopeRecord,
        launch: &ScopeLaunch,
        pending: &HerdrPending,
    ) -> Result<(), CoreError> {
        let _ = (record, launch, pending);
        Err(unsupported("reserve_herdr"))
    }

    fn pending_for_key(&self, key: &ServiceKey) -> Result<Option<HerdrPending>, CoreError> {
        let _ = key;
        Err(unsupported("pending_for_key"))
    }

    fn pending_for_scope(&self, scope_id: &ScopeId) -> Result<Option<HerdrPending>, CoreError> {
        let _ = scope_id;
        Err(unsupported("pending_for_scope"))
    }

    fn pending_keys(&self) -> Result<Vec<HerdrPending>, CoreError> {
        Err(unsupported("pending_keys"))
    }

    /// 唯一已驗證原服務完成登錄後，才可原子撤除 gate。
    fn complete_herdr(&self, record: &ScopeRecord, launch: &ScopeLaunch) -> Result<(), CoreError> {
        let _ = (record, launch);
        Err(unsupported("complete_herdr"))
    }

    /// 解除、狀態與事件共用一個交易；重複或錯 scope 不得成功。
    fn resolve_herdr(
        &self,
        scope_id: &ScopeId,
        phase: crate::types::HerdrPendingPhase,
        status: ProcessStatus,
        event: &ScopeEvent,
    ) -> Result<(), CoreError> {
        let _ = (scope_id, phase, status, event);
        Err(unsupported("resolve_herdr"))
    }

    /// Herdr snapshot、OS 狀態與外部退出事件在同一交易更新。
    fn save_reconciled(
        &self,
        record: &ScopeRecord,
        launch: &ScopeLaunch,
        event: Option<&ScopeEvent>,
    ) -> Result<(), CoreError> {
        self.save(&record.summary)?;
        self.save_launch(launch)?;
        if let Some(event) = event {
            self.append_event(event)?;
        }
        Ok(())
    }
}

fn unsupported(method: &str) -> CoreError {
    CoreError {
        code: crate::error::ErrorCode::InvalidRequest,
        message: format!("此 registry 實作尚未支援 {method}"),
    }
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

    /// 候選列舉已提供 listener 來源，專案盤點不需對每個 PID 重讀監聽表。
    fn observe_process(&self, domain: &ExecutionDomain, pid: u32) -> ProcessEvidence {
        self.observe(domain, pid)
    }
}
