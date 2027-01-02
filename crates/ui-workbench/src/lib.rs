//! ui-workbench：Bosk Phase 1 Workbench 壳层（issue #16）。
//!
//! 面板挂载状态：
//! - #18 Commit Graph → 中间 center 区（[`commit_graph`]：泳道 + 跳转 +
//!   viewmodels 流式快照；[`panels::CommitListPanel`] 的内容实现）
//! - #19 Diff → 底 dock 的 [`panels::DiffPanel`]（[`diff_view`]：
//!   只读 Diff 视图 + 文件列表联动 + LatestSlot 取消旧任务 + 大 diff 降级）
//! - #17 Sidebar → 左 dock 的 [`panels::SidebarPanel`]（[`sidebar`]：
//!   分支/远程/标签分组树 + 虚拟 Tree + 过滤搜索 + 右键菜单骨架 +
//!   Commit Graph 跳转联动）
//! - #20 Status → 底 dock 的 [`panels::StatusPanel`]（[`status_view`]：
//!   工作区 status 文件列表 + staged/unstaged/untracked/unmerged 分组 +
//!   虚拟列表 + watcher 防抖刷新 + 手动刷新；#115 增加每行显式「暂存」/
//!   「取消暂存」与工具栏「全部暂存」/「全部取消暂存」按钮，写路径全部经
//!   `git-write` API，操作后刷新 Status / 提交面板，失败展示 `index.lock`
//!   等错误并可重试）
//! - #66 GitHub PR → 中间 center 区标签页 [`panels::PullRequestPanel`]
//!   （[`github_pr`] + [`pr_panel`]：PR 列表过滤 / 分支↔PR 徽标 / 只读详情 /
//!   checks / PR diff；#67 增加 checkout/worktree 与显式确认的 PR 写操作）
//! - #96 提交 / Amend → 底 dock [`panels::CommitPanel`]（[`commit_panel`]：
//!   暂存列表 + 多行提交信息编辑框 + 提交/Amend/allow-empty/签名覆盖 +
//!   钩子拒绝输出与按仓库草稿保留；写路径全部经 `git-write` API）
//! - #94 冲突解决 → 底 dock [`panels::ConflictPanel`]（[`conflict_panel`]：
//!   GPUI Kit `DiffConflict` 三方可视化（rebase 语义标签）+ 逐 hunk
//!   Ours/Theirs/Both/Manual 选择 + 显式写入/标记已解决/Continue/Abort；
//!   Quick Sync 冲突状态关联）
//! - #135 AI 提交信息 UI → 提交面板「✨ 生成信息」（`Cmd/Ctrl+G`）→ 草稿待确认
//!   （对比 / 采用 / 撤销 / 更简洁 / 更详细 / 换措辞），同意用途 `commit_message`
//!   与冲突合并隔离，暂存区树哈希 stale 提示，规则模板静默回退；只填草稿绝不自动提交
//! - #133 AI 冲突合并 UI → 冲突面板逐 hunk / 全部「AI 解决」（[`ai_conflict`]：
//!   每仓库+provider 同意对话框（精确 N 行提示）、resolution+理由+置信度展示、
//!   逐 hunk Accept/Reject/手改，Accept 仅映射 `HunkChoice` 仍走显式 apply/stage/
//!   Continue，schema 回退仅展示冲突；[`ai_settings`] Preferences「AI」页：BYOK
//!   provider / API key 只进 OS keychain / 脱敏规则 / 同意管理 + 平凡冲突审核队列）
//! - #105 提交签名 → Preferences [`signing_ui::signing_page`]（Commit Signing
//!   设置 + plan/apply + GitHub 公钥上传/比对/删除）+ Commit Graph / Diff
//!   详情签名徽标（本地 `%G?`/verify-commit → Good/Bad/Unknown/Unsigned；
//!   GitHub commit verification API → Verified / Unverified + 原因诊断；
//!   只信 git 本地验证与 GitHub API，绝不伪造 Verified）
//! - #92 身份管理 UI → Preferences → Identities（[`identity_ui::page::identity_page`]：
//!   profile 增删改、默认 profile、目录/remote 规则、SSH key 检查、显式开关
//!   「同步到 git config」includeIf plan/apply/revert）+ Repository → Identity
//!   （生效身份与来源、显式绑定/解绑、`git config --show-origin` 对照、repo-local
//!   同步）+ Workbench 状态栏活动标签身份（[`identity_ui::active_identity_display`]）
//! - #50 分列式多仓库 → [`columns`]（[`ColumnsView`]：每仓库一列 = 提交列表 +
//!   Diff 纵向组合；列宽拖拽 / 折叠为标签 / 恢复、列头仓库名+分支+状态 chips、
//!   `Cmd/Ctrl+1..9` 切列焦点、Project 保存/切换（`projects.json`）、可见列
//!   上限 6、watcher 三档降频（焦点实时 / 可见 ≥2s 慢轮询防抖合并 / 隐藏按需）、
//!   非焦点列仅轻量状态不加载历史与 Diff、列级错误边界；仓库列表面板右键
//!   「打开为分列」真实接入列视图）
//! - #126 LFS / SSH / 凭据助手 UI → [`lfs_ui`]（真实仓库 LFS 检测：缺失 git-lfs 时
//!   Workbench 横幅 + 状态栏 + Repository 详情显示 `InstallHint`，绝不自动安装；
//!   多标签按活动仓库刷新）、[`ssh_keys_ui`]（Commit Signing 页下方 SSH 公钥/agent
//!   合并列表 `in_agent` + GPG 路径/版本/可用性只读检查 + 显式刷新）、[`accounts_ui`]
//!   （Accounts 页多账号 `AccountManager`：token 只进 keychain / masked 输入 / 保存即清空 /
//!   列表仅「已配置/未配置」、添加/移除/Forget all/刷新/在线检查连接、未连接/错误态）。
//!
//! # 虚拟化纪律（docs/plan.md §8 R3，硬性门禁）
//!
//! **超过 [`virtual_list::MAX_NON_VIRTUAL_ROWS`]（100）行的列表一律使用
//! [`virtual_list`] 封装的虚拟容器（gpui-kit 虚拟 List），禁止把大集合
//! 直接铺进普通 `div().children(...)`。** GPUI 的默认模型是「状态变 →
//! notify → 重跑视图构建」，非虚拟大列表会把帧率拖到 12fps（plan.md
//! §4.3 实测教训）。Code Review 以此为门禁。

pub mod accounts_ui;
pub mod ai_commit;
pub mod ai_conflict;
pub mod ai_settings;
pub mod batch_ui;
pub mod blame_view;
pub mod columns;
pub mod commit_graph;
pub mod commit_panel;
pub mod conflict_panel;
pub mod diff_view;
pub mod file_history_view;
pub mod github_pr;
pub mod identity_ui;
pub mod lfs_ui;
pub mod my_work;
pub mod panels;
pub mod pr_ops;
pub mod pr_panel;
pub mod preferences;
pub mod repo_list;
pub mod settings;
pub mod sidebar;
pub mod signing_ui;
pub mod ssh_keys_ui;
pub mod state;
pub mod status_view;
pub mod virtual_list;
pub mod workbench;

pub use accounts_ui::{
    AccountConnectionStatus, AccountCredentialsSnapshot, AccountCredentialsTestOverrides,
    AccountCredentialsUi, AccountRowView, INPUT_FIELD_HOST, INPUT_FIELD_LOGIN, INPUT_FIELD_TOKEN,
    MAX_ACCOUNT_ROWS, account_check_button_id, account_connection_status_dom_id,
    account_remove_button_id, account_row_dom_id, account_token_status_dom_id,
    add_multi_account_from_inputs, check_multi_account_connection, forget_all_multi_accounts,
    multi_account_group, multi_account_index_path, multi_account_input_entity,
    multi_account_snapshot, refresh_multi_accounts, remove_multi_account,
};
pub use ai_commit::{
    AiCommitConsentPrompt, AiCommitController, AiCommitMsgDemoRun, COMMIT_AI_KEY_CONTEXT,
    CommitAiProbe, CommitVariant, GenerateCommitMessage, commit_key_bindings,
    commit_mode_for_options, draft_compare_summary, probe_commit, variant_directive,
};
pub use ai_conflict::{
    AiConflictDemoRun, AiConsentPrompt, AiFallbackInfo, AiPanelController, AiRequestScope,
    AiReviewDecision, HunkAiReview, suggestion_summary_text,
};
pub use ai_settings::{
    AI_CONSENT_FILE_NAME, AiProviderStatus, AiRuntime, AiRuntimeShared, AiTestOverrides,
    ai_api_key_input_entity, ai_page, ai_runtime_state, ai_text_input_entity, build_redactor,
    commit_message_options_from_ai_settings, configure_ai_test_overrides,
    context_options_from_ai_settings, default_key_ref_for_kind, delete_ai_api_key_from_keychain,
    evaluate_provider_status, grant_commit_message_ai_consent, grant_conflict_ai_consent,
    provider_config_from_ai_settings, provider_kind_from_key, revoke_commit_message_ai_consent,
    revoke_conflict_ai_consent, save_ai_api_key_to_keychain, set_ai_base_url, set_ai_model,
    set_ai_provider_kind, set_ai_redaction_setting, set_ai_rule_template_fallback,
};
pub use batch_ui::{
    BATCH_EVENT_CALLBACKS_PER_SECOND, BATCH_PANEL, BatchDemoRun, BatchPanel, BatchPhase,
    BatchUiConfig, BatchUiModel, BatchView, ConflictNotice, IssueKind, OperationChoice,
    PrecheckDisplayRow, ResultDisplayRow, batch_repo_display, commands_for_decision, conflict_kind,
    default_csv_path, dirty_policy_label, issue_policy_label, operation_display,
};
pub use blame_view::{
    BLAME_POLL_IDLE, BLAME_POLL_LOADING, BLAME_ROW_HEIGHT, BlameLoadState, BlameRows, BlameView,
    blame_tooltip_text, is_zero_oid, short_oid,
};
pub use columns::{
    AddColumnResult, COLUMN_RESIZE_HANDLE_WIDTH, ColumnEntry, ColumnLoadEvent, ColumnLoadKind,
    ColumnLoadStats, ColumnModel, ColumnProject, ColumnScheduler, ColumnTier, ColumnsOptions,
    ColumnsView, DEFAULT_COLUMN_WIDTH, DEFAULT_PROJECT_NAME, MAX_COLUMN_WIDTH, MAX_VISIBLE_COLUMNS,
    MIN_COLUMN_WIDTH, PROJECTS_FILE_NAME, PROJECTS_VERSION, ProjectColumn, ProjectStore,
    ProjectsFile, RefreshReason, RefreshRequest, SlotStats, VISIBLE_POLL_INTERVAL, clamp_width,
    load_restored_columns_mode, projects_file,
};
pub use commit_graph::{
    BenchRun, COMMIT_GRAPH_WINDOW, CommitFocusHub, CommitFocusRequest, CommitGraphRows,
    CommitGraphSession, GraphModel, GraphShared, JumpHub, JumpRequest, RefRow, RefsHub,
    RefsSnapshot, SessionEntry, SessionRegistry,
};
pub use commit_panel::{
    COMMIT_STAGED_ROW_HEIGHT, CommitDraft, CommitDraftStore, CommitFailureKind, CommitView,
    stored_commit_draft, submit_gate,
};
pub use conflict_panel::{
    CONFLICT_FILE_ROW_HEIGHT, ConflictActionKind, ConflictBanner, ConflictDemoRun,
    ConflictSnapshot, DiffConflictInfo, HunkAction, build_diff3_text, choice_label, hunk_side_text,
};
pub use diff_view::{
    AppDiff, ChangedFile, CommitSelection, DIFF_CACHE_MAX_ENTRIES, DIFF_CACHE_MAX_PATCH_BYTES,
    DIFF_DEGRADE_MAX_BYTES, DIFF_DEGRADE_MAX_LINE_LEN, DIFF_PUMP_INTERVAL, DiffBenchRun,
    DiffBridge, DiffPanelView, FileListPayload, FileMeta, GitRunError, PatchAnalysis, PatchContent,
    PatchPayload, SelectionHub, analyze_core_patch, parse_numstat_z, run_git_bounded,
};
pub use file_history_view::{
    FILE_HISTORY_POLL_IDLE, FILE_HISTORY_POLL_LOADING, FILE_HISTORY_ROW_HEIGHT, FOLLOW_OFF_NOTICE,
    FileHistoryLoadState, FileHistoryRows, FileHistoryView, file_status_label,
    history_commit_tooltip, rename_annotation,
};
pub use github_pr::{
    DetectedRepo, GitHubPrApi, GitHubRemote, GitRemoteEntry, NOTIFICATION_MAX_EVENTS,
    NOTIFICATION_POLL_INTERVAL, PR_AUTO_REFRESH_INTERVAL, PR_DIFF_MAX_PATCH_BYTES, PrApi,
    PrApiFactory, PrConfig, PrDiffData, PrDisplayState, PrFilter, PrHub, PrHubFactory,
    PrHubFactoryOverride, PrOptions, PrPatchBuild, PrPhase, PrSnapshot, build_pr_patch,
    check_state_color_u32, format_updated_at, is_fork_pr, match_pr_to_branch,
    parse_git_remote_output, parse_github_remote_url, pr_base_label, pr_display_state,
    pr_head_label, read_git_remotes, read_local_branches, select_pr_repo, sort_branch_prs,
};
pub use identity_ui::{
    ActiveIdentityDisplay, GitConfigEntry, IdentityTestOverrides, IdentityUi, IdentityUiState,
    ProfileDraft, ProfileField, RepoIdentityView, ResolvedIdentityView, RuleKind,
    active_identity_display, identity_snapshot, identity_ui_revision, source_label,
};
pub use lfs_ui::{
    LfsRepoDetails, LfsStatusSummary, LfsTestOverrides, LfsUiRuntime, MAX_LFS_DETAIL_ROWS,
    configure_lfs_test_overrides, lfs_details_for_repo, lfs_install_hint_text,
    lfs_runtime_revision, lfs_summary_for_repo, render_lfs_hint_banner, repository_lfs_group,
    request_lfs_scan,
};
pub use my_work::{
    GitHubMyWorkApi, MY_WORK_AUTO_REFRESH_INTERVAL, MyWorkApi, MyWorkApiFactory, MyWorkHub,
    MyWorkOptions, MyWorkPhase, MyWorkSnapshot,
};
pub use panels::{
    BLAME_PANEL, BatchPanelRegistry, BlameDemoRun, BlamePanel, BlamePanelRegistry, COMMIT_PANEL,
    CONFLICT_PANEL, CommitListPanel, CommitListPanelRegistry, CommitPanel, ConflictPanel,
    ConflictPanelRegistry, DiffPanel, DiffPanelRegistry, FILE_HISTORY_PANEL, FileHistoryPanel,
    FileHistoryPanelRegistry, PR_PANEL, PrPanelRegistry, PullRequestPanel, RepoListPanelRegistry,
    SidebarPanel, StatusPanel, StatusPanelRegistry, activate_commit_graph_panel,
    activate_conflict_panel, activate_diff_panel, activate_pr_panel, install_default_layout,
    open_blame_panel_for_area, open_file_history_panel_for_area, register_workbench_panels,
    trigger_commit_jump,
};
pub use pr_ops::{
    PrCheckoutError, PrCheckoutOptions, PrCheckoutOutcome, default_pr_worktree_path,
    perform_pr_checkout, plan_pr_fetch_args, plan_pr_worktree_add_args_with_ref, pr_fetch_refspec,
    pr_local_branch, pr_tracking_ref,
};
pub use pr_panel::{
    BranchCleanupRows, CLEANUP_ROW_HEIGHT, PR_FILE_ROW_HEIGHT, PR_ROW_HEIGHT, PrDialogKind,
    PrFileRows, PrListRows, PrViewMode, filter_label,
};
pub use preferences::{
    ACCOUNTS_PREFERENCES_PAGE_INDEX, AI_PREFERENCES_PAGE_INDEX,
    COMMIT_SIGNING_PREFERENCES_PAGE_INDEX, REPOSITORY_PREFERENCES_PAGE_INDEX, SettingsGlobal,
    open_preferences, open_preferences_ai, open_preferences_ai_section, open_preferences_section,
    preferences_pages,
};
pub use repo_list::{
    DEFAULT_STATUS_WORKERS, GroupRow, REPO_LIST_PANEL, REPO_LIST_ROW_HEIGHT, RemoveRepoOutcome,
    RepoEntry, RepoListAutoFocus, RepoListOptions, RepoListPanel, RepoListProjection, RepoListRow,
    RepoListRows, RepoListView, RepoRowAction, RepoSnapshot, RepoSort, RepoStatusInfo,
    RepoStatusPhase, RootScanPhase, STATUS_REFRESH_MIN_INTERVAL, ScanDiffSummary,
    StatusGateDecision, StatusRefreshGate, WORKSPACE_CACHE_DIR, WORKSPACE_STATE_VERSION,
    WORKSPACES_FILE_NAME, WorkspaceHub, WorkspaceHubConfig, WorkspaceHubGlobal,
    WorkspaceRootSnapshot, WorkspaceSnapshot, WorkspaceStore, build_repo_projection, display_path,
    install_workspace_hub, normalize_absolute_path, path_key, row_element_id, workspace_cache_path,
};
pub use settings::{SETTINGS_FILE_NAME, Settings, SettingsStore, keys as settings_keys};
pub use sidebar::{
    LOCAL_GROUP_ID, REMOTES_GROUP_ID, RefLeaf, RemoteGroup, SIDEBAR_ROW_HEIGHT, SidebarBenchRun,
    SidebarTreeData, SidebarView, TAGS_GROUP_ID, leaf_id, remote_group_id,
};
pub use signing_ui::{
    CommitVerificationOutcome, GitHubConnectionSource, GitHubKeyDeleteTarget, GitHubKeyKind,
    GitHubTestConnection, GitHubVerificationState, GpgArmoredSource, KeyDiscoveryResult,
    PlanPreview, PlanPreviewRow, RowSignatureMap, SigningForm, SigningScopeChoice,
    SigningTestOverrides, SigningUi, SigningUiState, apply_signing_plan, cancel_delete_github_key,
    confirm_delete_github_key, describe_signature_info, discover_signing_keys,
    export_gpg_public_key, form_from_settings, github_connection_source,
    github_verification_diagnosis, github_verification_from_api, list_github_keys_blocking,
    load_row_signatures, local_signature_badge_color, local_signature_badge_label,
    matching_uploaded_gpg, matching_uploaded_ssh, parse_row_signatures_output,
    preview_signing_plan, preview_signing_plan_blocking, refresh_github_signing_keys,
    refresh_signing_keys, request_delete_github_key, resolve_gpg_selection, resolve_ssh_selection,
    signing_page, signing_snapshot, upload_gpg_key_to_github, upload_ssh_key_to_github,
    upsert_allowed_signer_action, verify_commit_details_blocking,
};
pub use ssh_keys_ui::{
    GpgEnvironmentStatus, MAX_SSH_KEY_ROWS, MAX_SSH_WARNING_ROWS, SshManagerSnapshot,
    SshManagerTestOverrides, SshManagerUi, configure_ssh_manager_test_overrides,
    effective_gpg_program, effective_ssh_dir, ensure_ssh_manager_loaded, gpg_environment_group,
    probe_ssh_and_gpg_blocking, refresh_ssh_manager, ssh_agent_state_label, ssh_agent_unavailable,
    ssh_entry_name, ssh_key_agent_group, ssh_manager_snapshot,
};
pub use state::{LayoutStore, STATE_VERSION, TabState, WorkbenchState, default_state_dir};
pub use status_view::{
    FlatRow, STATUS_ROW_HEIGHT, StageFailureKind, StageOperation, StageRowAction, StatusBenchRun,
    StatusCounts, StatusGroup, StatusHub, StatusRow, StatusRows, StatusSnapshot, StatusView,
    StatusViewData, classify_stage_error, describe_stage_error, kind_letter, row_stage_action,
    row_stage_paths, state_letter,
};
pub use virtual_list::{PlaceholderRows, RowProvider, VirtualListDelegate, virtual_list_state};
pub use workbench::{
    ActivateRepoTab1, ActivateRepoTab2, ActivateRepoTab3, ActivateRepoTab4, ActivateRepoTab5,
    ActivateRepoTab6, ActivateRepoTab7, ActivateRepoTab8, ActivateRepoTab9, ColumnsDemoRun,
    MyWorkRows, NotificationCenterEntry, NotificationCenterRows, OpenPreferences, WINDOW_TITLE,
    WorkbenchOpener, WorkbenchView, default_repos, open_repo_in_columns,
    open_repo_in_columns_with_window, open_repo_in_workbench, open_repo_in_workbench_with_window,
    preferences_key_bindings, tab_action_bindings,
};
