use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use ads_auth::AuthService;
use ads_runtime::PromptQueueService;
use ads_runtime::scheduler::{ScheduleCompiler, SchedulerRuntime};
use ads_state::{UpstreamCredentialStore, WorkspaceDb};

use crate::web_push::WebPushService;
use crate::ws::WebSocketHub;
use crate::{CookieSecureMode, TrustedProxies};

#[derive(Clone)]
pub struct AppState {
    pub auth: Arc<AuthService>,
    pub login_semaphore: Arc<tokio::sync::Semaphore>,
    pub cookie_secure: CookieSecureMode,
    pub trusted_proxies: Arc<TrustedProxies>,
    pub allowed_dirs: Arc<Vec<PathBuf>>,
    pub allowed_origins: Arc<HashSet<String>>,
    pub client_dir: Option<Arc<PathBuf>>,
    pub workspace_db: Arc<WorkspaceDb>,
    pub default_workspace_root: Arc<PathBuf>,
    pub workspace_state_dir: Arc<PathBuf>,
    pub ws: Arc<WebSocketHub>,
    pub prompt_queue: Option<Arc<PromptQueueService>>,
    pub schedule_compiler: Option<Arc<dyn ScheduleCompiler>>,
    pub scheduler: Option<Arc<SchedulerRuntime>>,
    pub pull_request_manager: Arc<crate::routes::pull_requests::PullRequestManager>,
    pub issue_manager: Arc<crate::routes::issues::IssueManager>,
    pub web_push: Arc<WebPushService>,
    pub runtime_registry: Option<Arc<crate::runtimes::RuntimeRegistry>>,
    pub credential_store: Option<UpstreamCredentialStore>,
    pub started_at: Instant,
}

impl AppState {
    pub(crate) fn credential_store(&self) -> UpstreamCredentialStore {
        self.credential_store
            .clone()
            .unwrap_or_else(|| UpstreamCredentialStore::for_state_db(self.auth.db().path()))
    }
}
