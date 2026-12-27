//! A transport-injected print and bidirectional SDK service over the desktop
//! composition root and its existing execution, permission and session owners.
mod cleanup;
pub mod config;
pub mod control_plane;
pub mod exit_codes;
pub mod host;
pub mod io;
pub mod output;
pub mod output_adapter;
pub mod permission_prompt_notify;
pub mod queued_commands;
pub mod remote_ui;
pub mod resume_truncation;
mod run;
mod sdk_mcp_call;
mod sdk_mcp_server_controls;
mod sdk_mcp_transport;
mod sdk_prompt_suggestions;
pub mod session;
mod stdio;
pub mod stream_json;
pub mod stream_json_input;
pub mod structured_output;

pub use cleanup::{HeadlessCleanup, HeadlessCleanupStatus};
pub use config::{
    HeadlessConfig, HeadlessOptions, ImageSource, InputFormat, OutputFormat, PermissionMode,
    SessionStart, Utf16JsonProjection,
};
pub use host::HeadlessHostServices;
pub use io::HeadlessIo;
use lingxi_core::host::OutputStream;
pub use sdk_mcp_call::{
    LocalMcpStagedFileStore, McpStagedFile, McpStagedFileError, McpStagedFileStore,
};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

pub use llm_runtime::model::user_agent::CLAUDE_CODE_REFERENCE_VERSION;

/// Version of the CLI control and stream-JSON protocol. Provider HTTP
/// attribution and persisted session formats have independent baselines.
const SDK_REFERENCE_VERSION: &str = "2.1.358";

/// Notifications supplied by the embedding host. No process signal handlers
/// are installed by the service.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeadlessSignal {
    /// Interrupt the active turn without requiring the host to install an OS signal handler.
    Interrupt,
    /// Request graceful shutdown of the headless service.
    Shutdown,
    /// The injected output transport has disconnected.
    OutputClosed,
    /// Report a process-style termination signal from the embedding host.
    Terminate {
        /// Numeric signal value used to produce the process-style exit status.
        signal: i32,
    },
}

/// Host-provided lifecycle notifications consumed by a headless run.
///
/// This receiver lets an embedding application forward interrupt, shutdown,
/// termination, and output-closure events without installing process handlers.
pub struct HeadlessSignals {
    receiver: tokio::sync::mpsc::UnboundedReceiver<HeadlessSignal>,
}
impl HeadlessSignals {
    /// Wrap an existing channel receiver as the run's signal source.
    pub fn new(receiver: tokio::sync::mpsc::UnboundedReceiver<HeadlessSignal>) -> Self {
        Self { receiver }
    }
    /// Create a signal sender and the corresponding receiver wrapper.
    pub fn channel() -> (tokio::sync::mpsc::UnboundedSender<HeadlessSignal>, Self) {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        (sender, Self::new(receiver))
    }
}
impl Default for HeadlessSignals {
    fn default() -> Self {
        Self::channel().1
    }
}

impl HeadlessSignal {
    fn cancel_reason(self) -> orchestrator::prompt::mid_turn_input::CancelReason {
        use orchestrator::prompt::mid_turn_input::CancelReason;

        match self {
            // Native's SIGINT handler aborts with `user-cancel`; keep it on the
            // ordinary user-interruption path, including print-mode startup.
            Self::Interrupt => CancelReason::UserInterrupt,
            // These are host lifecycle events. Native's shutdown abort uses
            // reason `shutdown` and persists its interruption marker with the
            // `interruptedByShutdown` flag.
            Self::Shutdown | Self::OutputClosed | Self::Terminate { .. } => {
                CancelReason::ServiceShutdown
            }
        }
    }
}

/// Top-level cause reported when a headless invocation exits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HeadlessExitReason {
    /// The invocation reached its normal terminal result.
    Completed,
    /// Configuration or input validation failed before execution could proceed.
    InvalidInput,
    /// Runtime setup, execution, or shutdown failed.
    RuntimeError,
    /// The host interrupted the active invocation.
    Interrupted,
    /// The host reported process-style termination.
    Terminated {
        /// Numeric signal value supplied by the embedding host.
        signal: i32,
    },
    /// The output transport could not deliver the final output.
    OutputError,
    /// The host requested cancellation or service shutdown.
    Cancelled,
}

/// State of the model/runtime execution, separate from shutdown and delivery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HeadlessExecutionStatus {
    /// Runtime execution did not start.
    NotStarted,
    /// Runtime execution completed with a successful status.
    Succeeded,
    /// Runtime execution completed with a failure status.
    Failed,
    /// Runtime execution was interrupted by the host.
    Interrupted,
    /// Runtime execution was terminated by a host-reported signal.
    Terminated {
        /// Numeric signal value supplied by the embedding host.
        signal: i32,
    },
    /// Runtime execution was cancelled during shutdown.
    Cancelled,
}

/// State of the runtime's resource shutdown and persistence drain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HeadlessShutdownStatus {
    /// Runtime shutdown was not started.
    NotStarted,
    /// Shutdown barriers completed successfully.
    Complete,
    /// At least one shutdown barrier remains incomplete.
    Incomplete,
}

/// Whether final output was delivered to the injected transport.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HeadlessDeliveryStatus {
    /// Final output and the writer shutdown barrier completed.
    Complete,
    /// Output delivery failed or was stopped before completion.
    Failed,
}

/// Internal service outcome; this does not add fields to the native wire.
#[derive(Clone, Debug)]
pub struct HeadlessExit {
    /// Process-style status code selected for the invocation.
    pub code: i32,
    /// High-level cause for the invocation's exit.
    pub reason: HeadlessExitReason,
    /// Session identifier when session initialization succeeded.
    pub session_id: Option<String>,
    /// Configuration, startup, or runtime error messages.
    pub errors: Vec<String>,
    /// Outcome of model/runtime execution, independent of shutdown.
    pub execution: HeadlessExecutionStatus,
    /// Outcome of resource shutdown and persistence draining.
    pub shutdown: HeadlessShutdownStatus,
    /// Outcome of writing final output to the host-provided transport.
    pub delivery: HeadlessDeliveryStatus,
    /// Errors encountered while shutting down runtime resources.
    pub shutdown_errors: Vec<String>,
    /// Errors encountered while writing or flushing output.
    pub delivery_errors: Vec<String>,
    /// Present when the initial drain was incomplete. The retained supervisor
    /// continues cleanup even if this diagnostic handle is dropped.
    pub cleanup: Option<HeadlessCleanup>,
}

pub(crate) struct HeadlessRuntime {
    inner: crate::desktop::DesktopRuntime,
    pub(crate) services: Arc<dyn HeadlessHostServices>,
    prompt_suggestions: Arc<run::suggestions::SdkPromptSuggestions>,
    native_endpoint_is_first_party: bool,
    native_catalog_user_agent: Option<llm_runtime::model::user_agent::UserAgentEnv>,
    pub(crate) output: io::Output,
    pub(crate) stdout: io::Output,
    pub(crate) shutdown: CancellationToken,
    active_turn: Mutex<CancellationToken>,
    cancel_reason: orchestrator::prompt::mid_turn_input::CancelReasonFlag,
    failures: Mutex<Vec<String>>,
    execution_errors: Arc<Mutex<Vec<String>>>,
    max_turns: Option<u32>,
    execution_code: std::sync::atomic::AtomicI32,
    execution_interrupted: std::sync::atomic::AtomicBool,
    shutdown_complete: std::sync::atomic::AtomicBool,
}
impl std::ops::Deref for HeadlessRuntime {
    type Target = crate::desktop::DesktopRuntime;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}
impl HeadlessRuntime {
    fn record_execution_error(&self, error: impl ToString) {
        self.execution_errors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(error.to_string());
    }

    pub(crate) fn turn_cancel(&self) -> CancellationToken {
        let mut active_turn = self
            .active_turn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Once the service token is cancelled, keep the lifecycle reason that
        // was recorded by the signal owner. Otherwise each newly admitted turn
        // starts with the ordinary Ctrl+C / ESC default.
        if !self.shutdown.is_cancelled() {
            self.cancel_reason.reset();
        }
        let token = self.shutdown.child_token();
        *active_turn = token.clone();
        token
    }
    fn set_cancel_reason(&self, reason: orchestrator::prompt::mid_turn_input::CancelReason) {
        self.cancel_reason.set(reason);
    }
    fn interrupt_for_signal(
        &self,
        reason: orchestrator::prompt::mid_turn_input::CancelReason,
        shutdown: bool,
    ) {
        // Serialize a signal's cause and cancellation with turn creation. If
        // a turn starts first, this signal claims and cancels that new token;
        // if the signal wins, a shutdown token keeps the reason from being
        // reset by a concurrent admission.
        let active_turn = self
            .active_turn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.cancel_reason.set(reason);
        if shutdown {
            self.shutdown.cancel();
        }
        active_turn.cancel();
    }
    pub(crate) async fn headless_command_catalog(&self) -> command_api::HeadlessCommandCatalog {
        host::configure_native_command_catalog(
            &self.inner,
            self.native_catalog_user_agent.as_ref(),
            self.services.as_ref(),
        )
        .await;
        self.dispatcher.headless_command_catalog().await
    }
    fn interrupt(&self) {
        self.active_turn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cancel();
    }
}

/// Execute an accepted headless session. The task owns execution and durable
/// cleanup, so dropping this waiter does not drop a running tool or its receipt.
pub async fn run(
    config: HeadlessConfig,
    services: Arc<dyn HeadlessHostServices>,
    io: HeadlessIo,
    signals: HeadlessSignals,
) -> HeadlessExit {
    let waiter_cancel = CancellationToken::new();
    let _waiter_guard = CancelWaiterOnDrop(waiter_cancel.clone());
    match tokio::spawn(run_owned(config, services, io, signals, waiter_cancel)).await {
        Ok(exit) => exit,
        Err(error) => HeadlessExit {
            code: exit_codes::RUNTIME_ERROR,
            reason: HeadlessExitReason::RuntimeError,
            session_id: None,
            errors: vec![error.to_string()],
            execution: HeadlessExecutionStatus::Failed,
            shutdown: HeadlessShutdownStatus::Incomplete,
            delivery: HeadlessDeliveryStatus::Complete,
            shutdown_errors: vec![error.to_string()],
            delivery_errors: Vec::new(),
            cleanup: None,
        },
    }
}

struct CancelWaiterOnDrop(CancellationToken);
impl Drop for CancelWaiterOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

struct SignalWatcher(Option<tokio::task::JoinHandle<()>>);
impl Drop for SignalWatcher {
    fn drop(&mut self) {
        if let Some(task) = &self.0 {
            task.abort();
        }
    }
}
impl SignalWatcher {
    async fn stop(&mut self) {
        if let Some(task) = self.0.take() {
            task.abort();
            let _ = task.await;
        }
    }
}

struct HeadlessPermissionRequestSink;
struct HeadlessDesktopDiagnostics(io::Output);
#[async_trait::async_trait]
impl crate::desktop::DesktopDiagnosticSink for HeadlessDesktopDiagnostics {
    async fn stderr_line(&self, line: &str) {
        let _ = self.0.write_line(line).await;
    }
}

#[async_trait::async_trait]
impl client::adapter::PermissionRequestSink for HeadlessPermissionRequestSink {
    async fn emit_request(&self, _request: client::protocol::permission::PermissionRequest) {
        // Headless always installs either its control gate or deny-on-ask.
        debug_assert!(false, "headless permission transport was not installed");
    }
}

async fn run_owned(
    mut config: HeadlessConfig,
    services: Arc<dyn HeadlessHostServices>,
    mut io: HeadlessIo,
    mut signals: HeadlessSignals,
    waiter_cancel: CancellationToken,
) -> HeadlessExit {
    let mut exit = HeadlessExit {
        code: 0,
        reason: HeadlessExitReason::Completed,
        session_id: None,
        errors: Vec::new(),
        execution: HeadlessExecutionStatus::NotStarted,
        shutdown: HeadlessShutdownStatus::NotStarted,
        delivery: HeadlessDeliveryStatus::Complete,
        shutdown_errors: Vec::new(),
        delivery_errors: Vec::new(),
        cleanup: None,
    };
    let input_format = config.options.input_format;
    let max_turns = config.desktop.max_turns;
    let last_signal = Arc::new(Mutex::new(None));
    let runtime_slot: Arc<Mutex<Option<Arc<HeadlessRuntime>>>> = Arc::new(Mutex::new(None));
    let plane_slot: Arc<Mutex<Option<Arc<control_plane::StdioControlPlane>>>> =
        Arc::new(Mutex::new(None));
    let startup_cancel = CancellationToken::new();
    let signal_runtime = runtime_slot.clone();
    let signal_plane = plane_slot.clone();
    let signal_result = last_signal.clone();
    let signal_startup = startup_cancel.clone();
    let signal_stdout = io.stdout.clone();
    let signal_stderr = io.stderr.clone();
    let mut watcher = SignalWatcher(Some(tokio::spawn(async move {
        let mut signals_open = true;
        let mut print_interrupt_deadline = None;
        loop {
            let signal = tokio::select! {
                _ = async {
                    match print_interrupt_deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    // Native 2.1.293 externally clocks the remaining stdout
                    // drain for two seconds after print SIGINT, then exits 0.
                    signal_stdout.abort_delivery("Headless print interrupt drain deadline reached");
                    signal_stderr.abort_delivery("Headless print interrupt drain deadline reached");
                    break;
                },
                signal = signals.receiver.recv(), if signals_open => {
                    if let Some(signal) = signal { signal } else {
                        signals_open = false;
                        continue;
                    }
                },
                _ = waiter_cancel.cancelled() => HeadlessSignal::Shutdown,
                _ = signal_stdout.delivery_cancelled() => HeadlessSignal::OutputClosed,
                _ = signal_stderr.delivery_cancelled() => HeadlessSignal::OutputClosed,
            };
            if signal == HeadlessSignal::OutputClosed && print_interrupt_deadline.is_some() {
                // A transport failure during the signal's drain cannot
                // replace the print handler's already selected exit code 0.
                signal_stdout.abort_delivery("Headless print interrupt delivery stopped");
                signal_stderr.abort_delivery("Headless print interrupt delivery stopped");
                break;
            }
            *signal_result
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(signal);
            let print_interrupt =
                signal == HeadlessSignal::Interrupt && input_format != InputFormat::StreamJson;
            if print_interrupt {
                print_interrupt_deadline.get_or_insert_with(|| {
                    tokio::time::Instant::now() + std::time::Duration::from_secs(2)
                });
            }
            if matches!(
                signal,
                HeadlessSignal::Shutdown
                    | HeadlessSignal::OutputClosed
                    | HeadlessSignal::Terminate { .. }
            ) {
                signal_stdout.abort_delivery("Headless output delivery cancelled by shutdown");
                signal_stderr.abort_delivery("Headless diagnostic delivery cancelled by shutdown");
            }
            if input_format != InputFormat::StreamJson
                || !matches!(signal, HeadlessSignal::Interrupt)
            {
                signal_startup.cancel();
            }
            let runtime = signal_runtime
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let plane = signal_plane
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(runtime) = runtime {
                let startup_cancelled = signal_startup.is_cancelled();
                runtime.interrupt_for_signal(signal.cancel_reason(), startup_cancelled);
                if let Some(plane) = &plane {
                    plane.cancel_active_turn().await;
                }
                if startup_cancelled {
                    // The print owner continues polling execution and owns
                    // task settlement. Keep this watcher free to bound I/O.
                    if !print_interrupt {
                        run::shutdown_tasks(&runtime).await;
                    }
                }
            }
            if !matches!(signal, HeadlessSignal::Interrupt) {
                if let Some(plane) = &plane {
                    plane.shutdown("Session terminated").await;
                }
                break;
            }
        }
    })));
    let options = &mut config.options;
    let invalid = options.validation_error();
    if let Some(message) = invalid {
        let _ = io.stderr.write_line(message).await;
        exit.code = exit_codes::ARGV_ERROR;
        exit.reason = HeadlessExitReason::InvalidInput;
        exit.errors.push(message.into());
        return finish_delivery(exit, &io.stdout, &io.stderr, &last_signal, input_format).await;
    }
    if options.rewind_files.is_none()
        && options.input_format == InputFormat::Text
        && !io.input_is_terminal
    {
        use tokio::io::AsyncReadExt;
        let mut prompt = String::new();
        let read = tokio::select! {
            outcome = io.input.read_to_string(&mut prompt) => Some(outcome),
            _ = startup_cancel.cancelled() => None,
        };
        let Some(read) = read else {
            let signal = *last_signal
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match signal {
                Some(HeadlessSignal::Shutdown) => {
                    exit.code = exit_codes::SIGINT;
                    exit.reason = HeadlessExitReason::Cancelled;
                    exit.execution = HeadlessExecutionStatus::Cancelled;
                }
                Some(HeadlessSignal::Terminate { signal }) => {
                    exit.code = 128 + signal;
                    exit.reason = HeadlessExitReason::Terminated { signal };
                    exit.execution = HeadlessExecutionStatus::Terminated { signal };
                }
                Some(HeadlessSignal::OutputClosed) => {
                    exit.code = exit_codes::RUNTIME_ERROR;
                    exit.reason = HeadlessExitReason::OutputError;
                }
                _ => {
                    exit.code = exit_codes::SIGINT;
                    exit.reason = HeadlessExitReason::Interrupted;
                    exit.execution = HeadlessExecutionStatus::Interrupted;
                }
            }
            return finish_delivery(exit, &io.stdout, &io.stderr, &last_signal, input_format).await;
        };
        match read {
            Ok(_) => {
                if !prompt.is_empty() {
                    options.prompt = Some(
                        match options.prompt.take().filter(|text| !text.is_empty()) {
                            Some(argument) => format!("{argument}\n{prompt}"),
                            None => prompt,
                        },
                    );
                }
            }
            Err(error) => {
                let message = error.to_string();
                let _ = io.stderr.write_line(&message).await;
                exit.code = exit_codes::RUNTIME_ERROR;
                exit.reason = HeadlessExitReason::RuntimeError;
                exit.errors.push(message);
                return finish_delivery(exit, &io.stdout, &io.stderr, &last_signal, input_format)
                    .await;
            }
        }
    }
    host::configure_desktop_request_state(&mut config.desktop, services.as_ref(), options);
    let environment_services = services.clone();
    config.desktop.request_environment_lookup = Some(
        llm_runtime::auth::anthropic::environment::EnvironmentLookup::new(move |name| {
            environment_services.environment_variable(name)
        }),
    );
    config.desktop.use_noop_permission_gate = true;
    config.desktop.deny_unresolved_ask = true;
    config.desktop.max_budget_usd = options.max_budget_usd;
    config.desktop.json_schema = options.json_schema.clone();
    config.desktop.max_structured_output_retries = options.max_structured_output_retries;
    if options.permission_prompts_none {
        config.desktop.injected_permission_gate = None;
    }
    let prepared = match session::prepare(
        &mut config.desktop,
        &config.session_start,
        options.rewind_files.is_some(),
    )
    .await
    {
        Ok(prepared) => prepared,
        Err(error) => {
            let _ = io.stderr.write_line(&format!("lingxi-cli: {error}")).await;
            exit.code = exit_codes::RUNTIME_ERROR;
            exit.reason = HeadlessExitReason::RuntimeError;
            exit.errors.push(error);
            return finish_delivery(exit, &io.stdout, &io.stderr, &last_signal, input_format).await;
        }
    };
    if let Some(message_id) = &options.rewind_files {
        match session::rewind_files(&config.desktop, prepared.as_ref(), message_id).await {
            Ok(outcome) => {
                if outcome.skipped_links > 0 {
                    let noun = if outcome.skipped_links == 1 {
                        "path was"
                    } else {
                        "paths were"
                    };
                    let _ = io.stderr.write_line(&format!("Warning: {} tracked {noun} skipped: the tracked path is (or became) a link or other non-regular file, its directory changed since the checkpoint, or its backup could not be safely read. Run with --debug for the paths.", outcome.skipped_links)).await;
                }
                let _ = io
                    .stdout
                    .write_line(&format!("Files rewound to state at message {message_id}."))
                    .await;
            }
            Err(error) => {
                let detail = if error.is_empty() {
                    "Unexpected error"
                } else {
                    &error
                };
                let _ = io.stderr.write_line(&format!("Error: {detail}")).await;
                exit.code = exit_codes::RUNTIME_ERROR;
                exit.reason = HeadlessExitReason::RuntimeError;
                exit.errors.push(error);
            }
        }
        return finish_delivery(exit, &io.stdout, &io.stderr, &last_signal, input_format).await;
    }
    // Native bare startup invalidates the SDK UI once for a new session.
    // A restored session already has its own initialization path.
    let startup_ui_invalidation = prepared.is_none()
        && config.desktop.customization_gates.bare
        && options.output_format == OutputFormat::StreamJson;
    let permission_mode = config.desktop.permission_mode;
    let local_text_command = options.output_format == OutputFormat::Text
        && options.prompt.as_deref().is_some_and(|prompt| {
            prompt.starts_with('/')
                && prompt.split_whitespace().next() != Some("/compact")
                && !run::is_goal_prompt(prompt)
        });
    let stream = match options.output_format {
        OutputFormat::Text if !local_text_command => Some(Arc::new(
            stream_json::StreamJsonStream::new_text_mode_placeholder(
                io.stdout.clone(),
                max_turns,
                options.max_budget_usd,
            ),
        )),
        OutputFormat::StreamJson => Some(Arc::new(stream_json::StreamJsonStream::new_placeholder(
            io.stdout.clone(),
        ))),
        OutputFormat::Json => Some(Arc::new(if options.verbose {
            stream_json::StreamJsonStream::new_verbose_json_mode_placeholder(io.stdout.clone())
        } else {
            stream_json::StreamJsonStream::new_json_mode_placeholder(io.stdout.clone())
        })),
        _ => None,
    };
    let sink: Option<Arc<dyn output::OutputSink>> = match options.output_format {
        OutputFormat::Text if local_text_command => Some(Arc::new(output::PlainSink::new(
            io.stdout.clone(),
            io.stderr.clone(),
        ))),
        OutputFormat::Ndjson => Some(Arc::new(output::JsonSink::new(
            lingxi_core::types::SessionId::new(),
            io.stdout.clone(),
        ))),
        _ => None,
    };
    let adapter: Arc<dyn OutputStream> = if let Some(stream) = &stream {
        stream.permission_prompts_none.store(
            options.permission_prompts_none,
            std::sync::atomic::Ordering::Release,
        );
        stream.set_flags(
            options.include_partial_messages,
            options.include_hook_events,
        );
        stream.set_forward_subagent_text(options.forward_subagent_text);
        stream.set_thinking_display(options.thinking_display.as_deref());
        stream.clone()
    } else {
        Arc::new(output_adapter::SinkAdapter::new(
            sink.as_ref().expect("plain output sink").clone(),
        ))
    };
    let plane = if options.input_format == InputFormat::StreamJson {
        let stream = stream.as_ref().expect("validated stream-json output");
        let plane = control_plane::StdioControlPlane::new(stream.outbound_tx());
        plane.set_session_id(stream.session_id_handle());
        Some(plane)
    } else {
        None
    };
    let gate = if let Some(plane) = &plane {
        if !options.permission_prompts_none {
            let gate = Arc::new(
                control_plane::StdioControlPermissionGate::new(plane.clone()).with_persist(
                    permission::PermissionPaths {
                        lingxi_home: config.desktop.lingxi_home.clone(),
                        cwd: config.desktop.cwd.clone(),
                    },
                ),
            );
            config.desktop.injected_permission_gate = Some(gate.clone());
            Some(gate)
        } else {
            config.desktop.injected_permission_gate = None;
            None
        }
    } else {
        None
    };
    if options.output_format == OutputFormat::StreamJson
        && config.desktop.injected_permission_gate.is_none()
    {
        let stream = stream.as_ref().expect("stream-json output");
        let output = plane.clone().unwrap_or_else(|| {
            let output = control_plane::StdioControlPlane::new(stream.outbound_tx());
            output.set_session_id(stream.session_id_handle());
            output
        });
        config.desktop.injected_permission_gate =
            Some(Arc::new(control_plane::PrintPermissionGate(output)));
    }
    // SessionStart commands can emit frames while build_prepared mounts
    // the session, before the catalog is ready for set_init_params. Share
    // the same fresh or restored identity with the control plane and hooks.
    if let (OutputFormat::StreamJson, Some(stream)) = (options.output_format, &stream) {
        let session_id = config
            .desktop
            .session_id_override
            .get_or_insert_with(|| uuid::Uuid::new_v4().to_string());
        *stream.session_id_handle().lock().await = session_id.clone();
    }
    let mut prepared_stdio = if let (Some(stream), Some(plane)) = (&stream, &plane) {
        // SDK initialize and resource controls can arrive while CLI servers
        // are connecting. The input loop joins discovery before model use.
        if !config.desktop.cli_mcp_servers.is_empty() {
            config.desktop.connect_mcp_in_background = true;
            config.desktop.defer_mcp_dials_until_sdk_ready = true;
        }
        let session_id = config
            .desktop
            .session_id_override
            .get_or_insert_with(|| uuid::Uuid::new_v4().to_string())
            .clone();
        if startup_ui_invalidation {
            // Queue the frame before the stdin router or control writers start.
            stream.emit_ui_invalidation(&session_id, jiff::Timestamp::now());
        }
        let delegate_factory = config.desktop.mcp_services_factory.take();
        let transport_plane = plane.clone();
        let transport_cwd = config.desktop.cwd.clone();
        config.desktop.mcp_services_factory = Some(Arc::new(move |base| {
            let base = match &delegate_factory {
                Some(factory) => factory(base),
                None => base,
            };
            let transport = sdk_mcp_transport::SdkMcpTransport::new(
                base,
                transport_plane.clone(),
                transport_cwd.clone(),
            );
            crate::desktop::DesktopMcpServices {
                transport: transport.clone(),
                raw_connections: transport,
            }
        }));
        *plane_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(plane.clone());
        Some(
            stdio::PreparedStdio::start(
                std::mem::replace(&mut io.input, Box::pin(tokio::io::empty())),
                io.stderr.clone(),
                options.replay_user_messages,
                session_id,
                stream.clone(),
                plane.clone(),
                startup_cancel.clone(),
            )
            .await,
        )
    } else {
        None
    };
    config.desktop.diagnostics = Some(Arc::new(HeadlessDesktopDiagnostics(io.stderr.clone())));
    // A first-party protocol profile may point at a local gateway. The SDK
    // reports the selected host separately from the protocol and pricing.
    let native_endpoint_is_first_party = url::Url::parse(&config.desktop.api_base)
        .is_ok_and(|url| url.host_str() == Some("api.anthropic.com") && url.port().is_none());
    let native_catalog_user_agent = config.desktop.user_agent_environment.clone();
    let inner = match session::build_prepared(
        config.desktop,
        prepared,
        adapter,
        Arc::new(HeadlessPermissionRequestSink),
    )
    .await
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let startup_refusal = matches!(
                &error.error,
                crate::desktop::BuildError::PolicyHelperStartup(_)
            );
            let message = error.to_string();
            let _ = io
                .stderr
                .write_line(&format!("lingxi-cli: {message}"))
                .await;
            exit.code = exit_codes::RUNTIME_ERROR;
            exit.reason = HeadlessExitReason::RuntimeError;
            exit.errors.push(message);
            exit.cleanup = error.cleanup;
            exit.shutdown = error.shutdown;
            close_prepared_stdio(
                &mut prepared_stdio,
                stream.as_deref(),
                &mut exit,
                startup_refusal,
            )
            .await;
            return finish_delivery(exit, &io.stdout, &io.stderr, &last_signal, input_format).await;
        }
    };
    let cancel_reason = orchestrator::prompt::mid_turn_input::CancelReasonFlag::new();
    let runtime = Arc::new(HeadlessRuntime {
        inner,
        services,
        prompt_suggestions: run::suggestions::SdkPromptSuggestions::new(
            options.prompt_suggestions_enabled(),
        ),
        native_endpoint_is_first_party,
        native_catalog_user_agent: native_catalog_user_agent.clone(),
        output: io.stderr.clone(),
        stdout: io.stdout.clone(),
        shutdown: CancellationToken::new(),
        active_turn: Mutex::new(CancellationToken::new()),
        cancel_reason: cancel_reason.clone(),
        failures: Mutex::new(Vec::new()),
        execution_errors: Arc::new(Mutex::new(Vec::new())),
        max_turns,
        execution_code: std::sync::atomic::AtomicI32::new(exit_codes::SUCCESS),
        execution_interrupted: std::sync::atomic::AtomicBool::new(false),
        shutdown_complete: std::sync::atomic::AtomicBool::new(false),
    });
    runtime.orchestrator.set_cancel_reason(cancel_reason);
    let session_id = runtime
        .orchestrator
        .session()
        .lock()
        .await
        .session_id
        .clone();
    exit.session_id = Some(session_id.to_string());
    if let Some(stream) = &stream {
        if startup_ui_invalidation && plane.is_none() {
            stream.emit_ui_invalidation(&session_id.as_uuid().to_string(), jiff::Timestamp::now());
        }
        stream.share_permission_denials(runtime.orchestrator.permission_denials_handle());
        stream.set_policy_helper_refusal_probe(runtime.policy_helper_refusal.clone());
    }
    if let Some(plane) = &plane {
        runtime
            .orchestrator
            .set_remote_ui_host(remote_ui::HeadlessRemoteUiHost::new(plane.clone()));
    }
    if let Some(gate) = gate {
        runtime.orchestrator.enable_stdio_permission_prompts();
        gate.set_prompt_notifier(Arc::new(
            permission_prompt_notify::OrchestratorPermissionPromptNotifier::new(
                &runtime.orchestrator,
                runtime.services.clone(),
            ),
        ));
    }
    if let Err(error) = runtime.services.runtime_ready(&runtime.inner).await {
        exit.code = exit_codes::RUNTIME_ERROR;
        exit.reason = HeadlessExitReason::RuntimeError;
        exit.errors.push(error.clone());
        // The host can reject an already assembled session. Stop admission
        // and drain accepted input while its transcript writer is still live.
        if let Some(mut prepared) = prepared_stdio.take() {
            exit.errors.extend(
                prepared
                    .shutdown_after_assembly_failure(
                        "Headless startup failed",
                        stdio::FailedStartupJournal::Unbound(
                            runtime.orchestrator.session_transcript_writer(),
                        ),
                    )
                    .await,
            );
        }
        let _ = runtime.output.write_line(&error).await;
        let report = runtime.session_lifecycle.shutdown_and_drain().await;
        exit.shutdown = if report.complete {
            HeadlessShutdownStatus::Complete
        } else {
            HeadlessShutdownStatus::Incomplete
        };
        exit.shutdown_errors = report.errors.clone();
        if !report.complete {
            exit.cleanup = Some(cleanup::retain_cleanup(runtime.clone(), report));
        }
        exit.errors.extend(exit.shutdown_errors.iter().cloned());
        close_prepared_stdio(&mut prepared_stdio, stream.as_deref(), &mut exit, false).await;
        return finish_delivery(exit, &io.stdout, &io.stderr, &last_signal, input_format).await;
    }
    host::configure_native_command_catalog(
        &runtime.inner,
        native_catalog_user_agent.as_ref(),
        runtime.services.as_ref(),
    )
    .await;
    *runtime_slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(runtime.clone());
    *plane_slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = plane.clone();
    if startup_cancel.is_cancelled() {
        if let Some(signal) = *last_signal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            runtime.set_cancel_reason(signal.cancel_reason());
        }
        runtime.shutdown.cancel();
        runtime.interrupt();
    }
    let policy_refusal = {
        let operation = async {
            match (stream.as_ref(), plane.clone()) {
                (Some(stream), Some(plane)) => {
                    run::run_stream_json_input_loop(
                        options,
                        &runtime,
                        stream.clone(),
                        permission_mode,
                        plane,
                        prepared_stdio
                            .take()
                            .expect("bidirectional transport prepared before build"),
                    )
                    .await
                }
                (Some(stream), None) => {
                    run::run_stream_json_print(options, &runtime, stream.clone(), permission_mode)
                        .await
                }
                (None, _) => {
                    run::run_oneshot(
                        options,
                        &runtime,
                        sink.as_ref().expect("plain sink").as_ref(),
                    )
                    .await
                }
            }
        };
        tokio::pin!(operation);
        let mut refusal_probe = runtime.policy_helper_refusal.clone();
        tokio::select! {
            biased;
            refusal = refusal_probe.wait() => {
                runtime.shutdown.cancel();
                runtime.interrupt();
                if let Some(plane) = &plane {
                    plane.shutdown("Policy helper refused").await;
                }
                // Keep polling the accepted operation so its own journal, reader,
                // control-plane, and auxiliary-task cleanup runs to completion.
                let _ = operation.as_mut().await;
                Some(refusal)
            }
            code = operation.as_mut() => {
                exit.code = code;
                None
            }
        }
    };
    let signal = *last_signal
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    exit.execution = if runtime
        .execution_interrupted
        .load(std::sync::atomic::Ordering::Acquire)
    {
        HeadlessExecutionStatus::Interrupted
    } else if runtime
        .execution_code
        .load(std::sync::atomic::Ordering::Acquire)
        == 0
    {
        HeadlessExecutionStatus::Succeeded
    } else {
        HeadlessExecutionStatus::Failed
    };
    exit.shutdown = if runtime
        .shutdown_complete
        .load(std::sync::atomic::Ordering::Acquire)
    {
        HeadlessShutdownStatus::Complete
    } else {
        HeadlessShutdownStatus::Incomplete
    };
    exit.reason = if exit.code == 0 {
        HeadlessExitReason::Completed
    } else {
        HeadlessExitReason::RuntimeError
    };
    match signal {
        Some(HeadlessSignal::Shutdown) => {
            exit.code = exit_codes::SIGINT;
            exit.reason = HeadlessExitReason::Cancelled;
            exit.execution = HeadlessExecutionStatus::Cancelled;
        }
        Some(HeadlessSignal::Terminate { signal }) => {
            exit.code = 128 + signal;
            exit.reason = HeadlessExitReason::Terminated { signal };
            exit.execution = HeadlessExecutionStatus::Terminated { signal };
        }
        Some(HeadlessSignal::OutputClosed) => {
            exit.code = exit_codes::RUNTIME_ERROR;
            exit.reason = HeadlessExitReason::OutputError;
        }
        Some(HeadlessSignal::Interrupt) if options.input_format != InputFormat::StreamJson => {
            exit.code = exit_codes::SUCCESS;
            exit.reason = HeadlessExitReason::Interrupted;
            if exit.execution != HeadlessExecutionStatus::Succeeded {
                exit.execution = HeadlessExecutionStatus::Interrupted;
            }
        }
        _ => {}
    }
    exit.errors.extend(
        runtime
            .execution_errors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .cloned(),
    );
    exit.shutdown_errors.extend(
        runtime
            .failures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .cloned(),
    );
    exit.errors.extend(exit.shutdown_errors.iter().cloned());
    if exit.shutdown == HeadlessShutdownStatus::Incomplete {
        exit.cleanup = Some(cleanup::retain_cleanup(
            runtime.clone(),
            crate::desktop::DesktopSessionShutdownReport {
                complete: false,
                errors: exit.shutdown_errors.clone(),
                ..Default::default()
            },
        ));
    }
    if let Some(stream) = stream {
        let finish = if policy_refusal.is_some() {
            stream.finish_before_runtime().await
        } else {
            stream.finish().await
        };
        if let Err(error) = finish {
            exit.delivery_errors.push(error.to_string());
        }
    }
    let mut exit = finish_delivery(exit, &io.stdout, &io.stderr, &last_signal, input_format).await;
    if let Some(refusal) = policy_refusal {
        exit.code = exit_codes::RUNTIME_ERROR;
        exit.reason = HeadlessExitReason::RuntimeError;
        exit.execution = HeadlessExecutionStatus::Failed;
        exit.errors.push(refusal.to_string());
        if let Err(error) = write_live_policy_refusal(&io.stderr, refusal.as_ref()).await {
            exit.delivery_errors.push(error.to_string());
            exit.delivery = HeadlessDeliveryStatus::Failed;
        }
    }
    watcher.stop().await;
    exit
}

async fn close_prepared_stdio(
    prepared: &mut Option<stdio::PreparedStdio>,
    stream: Option<&stream_json::StreamJsonStream>,
    exit: &mut HeadlessExit,
    startup_refusal: bool,
) {
    if let Some(prepared) = prepared.as_mut() {
        if let Err(error) = prepared.shutdown("Headless startup failed").await {
            exit.errors.push(error.to_string());
        }
    }
    if let Some(stream) = stream {
        let finish = if startup_refusal {
            stream.finish_before_runtime().await
        } else {
            stream.finish().await
        };
        if let Err(error) = finish {
            exit.delivery_errors.push(error.to_string());
        }
    }
}

async fn finish_delivery(
    mut exit: HeadlessExit,
    stdout: &io::Output,
    stderr: &io::Output,
    last_signal: &Mutex<Option<HeadlessSignal>>,
    input_format: InputFormat,
) -> HeadlessExit {
    for output in [stdout, stderr] {
        let result = output.flush().await;
        if let Some(error) = output.error() {
            exit.delivery_errors.push(error.message);
        } else if let Err(error) = result {
            exit.delivery_errors.push(error.to_string());
        }
    }
    exit.delivery_errors.sort();
    exit.delivery_errors.dedup();
    exit.errors.extend(exit.delivery_errors.iter().cloned());
    if !exit.delivery_errors.is_empty() {
        exit.delivery = HeadlessDeliveryStatus::Failed;
        if !matches!(
            exit.reason,
            HeadlessExitReason::Terminated { .. } | HeadlessExitReason::Cancelled
        ) {
            exit.code = exit_codes::RUNTIME_ERROR;
            exit.reason = HeadlessExitReason::OutputError;
        }
    }
    // Signals can arrive while any diagnostic or final frame is draining.
    match *last_signal
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
    {
        Some(HeadlessSignal::Terminate { signal }) => {
            exit.code = 128 + signal;
            exit.reason = HeadlessExitReason::Terminated { signal };
            exit.execution = HeadlessExecutionStatus::Terminated { signal };
        }
        Some(HeadlessSignal::Shutdown) => {
            exit.code = exit_codes::SIGINT;
            exit.reason = HeadlessExitReason::Cancelled;
            exit.execution = HeadlessExecutionStatus::Cancelled;
        }
        Some(HeadlessSignal::Interrupt) if input_format != InputFormat::StreamJson => {
            // Delivery may be incomplete after the native two-second grace;
            // that diagnostic is independent of the print signal exit code.
            exit.code = exit_codes::SUCCESS;
            exit.reason = HeadlessExitReason::Interrupted;
            if !matches!(
                exit.execution,
                HeadlessExecutionStatus::Succeeded | HeadlessExecutionStatus::NotStarted
            ) {
                exit.execution = HeadlessExecutionStatus::Interrupted;
            }
        }
        _ => {}
    }
    exit
}

async fn write_live_policy_refusal(
    stderr: &io::Output,
    refusal: &crate::desktop::PolicyHelperStartupError,
) -> std::io::Result<()> {
    let record = format!("\n{refusal}\n");
    stderr.write_record(record.as_bytes()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headless_signal_reason_preserves_native_user_cancel_and_shutdown_kinds() {
        use orchestrator::prompt::mid_turn_input::{CancelReason, CancelReasonFlag};

        let reason = CancelReasonFlag::new();
        reason.set(HeadlessSignal::Interrupt.cancel_reason());
        assert_eq!(reason.get(), CancelReason::UserInterrupt);
        reason.reset();
        for signal in [
            HeadlessSignal::Shutdown,
            HeadlessSignal::OutputClosed,
            HeadlessSignal::Terminate { signal: 15 },
        ] {
            reason.reset();
            reason.set(signal.cancel_reason());
            assert_eq!(reason.get(), CancelReason::ServiceShutdown);
        }
    }

    struct Host;
    #[async_trait::async_trait]
    impl HeadlessHostServices for Host {
        fn environment_variable(&self, _: &str) -> Option<String> {
            None
        }
        fn update_environment_variables(
            &self,
            _: std::collections::HashMap<String, String>,
        ) -> Result<(), String> {
            Ok(())
        }
    }

    struct RefusalProbeHost {
        probe: Arc<std::sync::Mutex<Option<crate::desktop::PolicyHelperRefusalProbe>>>,
        ready: Arc<tokio::sync::Notify>,
        orchestrator:
            Arc<std::sync::Mutex<Option<std::sync::Weak<orchestrator::ConversationOrchestrator>>>>,
    }

    #[async_trait::async_trait]
    impl HeadlessHostServices for RefusalProbeHost {
        async fn runtime_ready(
            &self,
            runtime: &crate::desktop::DesktopRuntime,
        ) -> Result<(), String> {
            *self.probe.lock().unwrap() = Some(runtime.policy_helper_refusal.clone());
            *self.orchestrator.lock().unwrap() = Some(Arc::downgrade(&runtime.orchestrator));
            self.ready.notify_one();
            Ok(())
        }

        fn environment_variable(&self, _: &str) -> Option<String> {
            None
        }

        fn update_environment_variables(
            &self,
            _: std::collections::HashMap<String, String>,
        ) -> Result<(), String> {
            Ok(())
        }
    }

    struct PendingInput {
        entered: Option<Arc<tokio::sync::Notify>>,
    }

    impl tokio::io::AsyncRead for PendingInput {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _context: &mut std::task::Context<'_>,
            _buffer: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            if let Some(entered) = self.entered.take() {
                entered.notify_one();
            }
            std::task::Poll::Pending
        }
    }

    #[tokio::test]
    async fn rejected_runtime_ready_journals_and_discards_accepted_input() {
        use tokio::io::AsyncReadExt;

        struct RejectHost {
            admitted: Arc<tokio::sync::Notify>,
            transcript: Mutex<Option<std::path::PathBuf>>,
        }

        #[async_trait::async_trait]
        impl HeadlessHostServices for RejectHost {
            async fn runtime_ready(
                &self,
                runtime: &crate::desktop::DesktopRuntime,
            ) -> Result<(), String> {
                self.admitted.notified().await;
                let writer = runtime.orchestrator.session_transcript_writer().unwrap();
                *self.transcript.lock().unwrap() = Some(writer.active_path());
                Err("host rejected session".into())
            }

            fn environment_variable(&self, _: &str) -> Option<String> {
                None
            }

            fn update_environment_variables(
                &self,
                _: std::collections::HashMap<String, String>,
            ) -> Result<(), String> {
                Ok(())
            }
        }

        let root = tempfile::tempdir().unwrap();
        let mut desktop = crate::desktop::DesktopConfig::default();
        desktop.cwd = root.path().join("project");
        std::fs::create_dir_all(&desktop.cwd).unwrap();
        desktop.lingxi_home = root.path().join("home");
        desktop.isolated_credential_storage = true;
        desktop.session_persistence = true;
        desktop.composition = Some(crate::desktop::DesktopSessionComposition::HeadlessCli);
        let host = Arc::new(RejectHost {
            admitted: Arc::new(tokio::sync::Notify::new()),
            transcript: Mutex::new(None),
        });
        let uuid = uuid::Uuid::new_v4().to_string();
        let frame = serde_json::json!({
            "type": "user", "uuid": uuid,
            "message": {"role": "user", "content": "queued before rejection"}
        });
        // The router reaches the pending read only after processing the first line.
        let input = std::io::Cursor::new(format!("{frame}\n").into_bytes()).chain(PendingInput {
            entered: Some(host.admitted.clone()),
        });
        let (stdout, mut reader) = tokio::io::duplex(64 * 1024);
        let exit = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            run(
                HeadlessConfig {
                    desktop,
                    options: HeadlessOptions {
                        input_format: InputFormat::StreamJson,
                        output_format: OutputFormat::StreamJson,
                        verbose: true,
                        ..Default::default()
                    },
                    session_start: SessionStart::New,
                },
                host.clone(),
                HeadlessIo::new(input, stdout, tokio::io::sink()),
                HeadlessSignals::default(),
            ),
        )
        .await
        .expect("runtime rejection must stop the open reader");
        assert_eq!(exit.reason, HeadlessExitReason::RuntimeError);
        assert_eq!(exit.errors, ["host rejected session"]);
        let path = host.transcript.lock().unwrap().take().unwrap();
        let enqueues: Vec<_> = std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|row| row["type"] == "queue-operation")
            .collect();
        assert_eq!(enqueues.len(), 1);
        assert_eq!(enqueues[0]["operation"], "enqueue");
        assert_eq!(enqueues[0]["content"], "queued before rejection");
        let mut output = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            reader.read_to_string(&mut output),
        )
        .await
        .unwrap()
        .unwrap();
        let states: Vec<_> = output
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|row| row["command_uuid"] == uuid)
            .map(|row| row["state"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(states, ["queued", "discarded"]);
    }

    #[tokio::test]
    async fn early_policy_refusal_has_no_final_print_frame_and_joins_the_writer() {
        use tokio::io::AsyncReadExt;

        for (verbose, refusal, expected) in [
            (true, true, &b""[..]),
            (false, true, &b""[..]),
            (true, false, &b"[]\n"[..]),
        ] {
            let (writer, mut reader) = tokio::io::duplex(128);
            let stream = if verbose {
                stream_json::StreamJsonStream::new_verbose_json_mode_placeholder(io::Output::new(
                    writer,
                ))
            } else {
                stream_json::StreamJsonStream::new_json_mode_placeholder(io::Output::new(writer))
            };
            let mut exit = HeadlessExit {
                code: exit_codes::RUNTIME_ERROR,
                reason: HeadlessExitReason::RuntimeError,
                session_id: None,
                errors: Vec::new(),
                execution: HeadlessExecutionStatus::NotStarted,
                shutdown: HeadlessShutdownStatus::NotStarted,
                delivery: HeadlessDeliveryStatus::Complete,
                shutdown_errors: Vec::new(),
                delivery_errors: Vec::new(),
                cleanup: None,
            };
            close_prepared_stdio(&mut None, Some(&stream), &mut exit, refusal).await;
            assert!(exit.delivery_errors.is_empty());
            // Dropping the already-joined writer cannot publish a late array.
            drop(stream);
            let mut actual = Vec::new();
            reader.read_to_end(&mut actual).await.unwrap();
            assert_eq!(actual, expected, "verbose={verbose}, refusal={refusal}");
            assert_eq!(exit.code, exit_codes::RUNTIME_ERROR);
        }
    }

    #[tokio::test]
    async fn live_policy_refusal_uses_one_newline_framed_stderr_record() {
        use tokio::io::AsyncReadExt;

        let fatal = crate::desktop::PolicyHelperStartupError::new(
            lingxi_core::settings::NativePolicyStartupFatal {
                source: lingxi_core::settings::NativePolicySource::ManagedFile,
                source_paths: Vec::new(),
                path: "policyHelpers.linux".into(),
                diagnostic: None,
            },
        );
        let (writer, mut reader) = tokio::io::duplex(64);
        let stderr = io::Output::new(writer);
        write_live_policy_refusal(&stderr, &fatal).await.unwrap();
        drop(stderr);
        let mut actual = Vec::new();
        reader.read_to_end(&mut actual).await.unwrap();
        assert_eq!(actual, b"\npolicyHelpers.linux\n");
    }

    #[tokio::test]
    async fn live_policy_refusal_cancels_pending_headless_input_and_suppresses_result() {
        use tokio::io::AsyncReadExt;

        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let input_entered = Arc::new(tokio::sync::Notify::new());
        let host_ready = Arc::new(tokio::sync::Notify::new());
        let probe = Arc::new(std::sync::Mutex::new(None));
        let orchestrator = Arc::new(std::sync::Mutex::new(None));
        let (stdout, mut stdout_reader) = tokio::io::duplex(64 * 1024);
        let (stderr, mut stderr_reader) = tokio::io::duplex(4096);
        let mut desktop = crate::desktop::DesktopConfig::default();
        desktop.cwd = project;
        desktop.lingxi_home = root.path().join("home");
        desktop.isolated_credential_storage = true;
        desktop.composition = Some(crate::desktop::DesktopSessionComposition::HeadlessCli);
        let run_task = tokio::spawn(run(
            HeadlessConfig {
                desktop,
                options: HeadlessOptions {
                    input_format: InputFormat::StreamJson,
                    output_format: OutputFormat::StreamJson,
                    verbose: true,
                    ..Default::default()
                },
                session_start: SessionStart::New,
            },
            Arc::new(RefusalProbeHost {
                probe: Arc::clone(&probe),
                ready: Arc::clone(&host_ready),
                orchestrator: Arc::clone(&orchestrator),
            }),
            HeadlessIo {
                input: Box::pin(PendingInput {
                    entered: Some(Arc::clone(&input_entered)),
                }),
                input_is_terminal: false,
                stdout: io::Output::new(stdout),
                stderr: io::Output::new(stderr),
            },
            HeadlessSignals::default(),
        ));

        tokio::time::timeout(std::time::Duration::from_secs(5), input_entered.notified())
            .await
            .expect("headless stdin reader should enter its pending read");
        tokio::time::timeout(std::time::Duration::from_secs(5), host_ready.notified())
            .await
            .expect("headless runtime should publish its refusal probe");
        let refusal_probe = probe.lock().unwrap().clone().unwrap();
        refusal_probe.trigger_for_test(crate::desktop::PolicyHelperStartupError::new(
            lingxi_core::settings::NativePolicyStartupFatal {
                source: lingxi_core::settings::NativePolicySource::ManagedFile,
                source_paths: Vec::new(),
                path: "policyHelpers.linux".into(),
                diagnostic: None,
            },
        ));
        drop(refusal_probe);

        let exit = tokio::time::timeout(std::time::Duration::from_secs(5), run_task)
            .await
            .expect("terminal refusal should stop the active headless input loop")
            .unwrap();
        assert_eq!(exit.code, exit_codes::RUNTIME_ERROR);
        assert_eq!(exit.reason, HeadlessExitReason::RuntimeError);
        assert_eq!(exit.execution, HeadlessExecutionStatus::Failed);
        assert_eq!(exit.delivery, HeadlessDeliveryStatus::Complete);
        assert!(
            orchestrator
                .lock()
                .unwrap()
                .as_ref()
                .expect("runtime owner probe was captured")
                .upgrade()
                .is_none(),
            "the final headless owner must release the orchestrator after run returns",
        );

        let mut actual_stdout = Vec::new();
        let stdout_eof = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            stdout_reader.read_to_end(&mut actual_stdout),
        )
        .await;
        assert!(
            stdout_eof.is_ok(),
            "stdout did not close after headless returned; shutdown={:?}, shutdown_errors={:?}, retained_cleanup={:?}",
            exit.shutdown,
            exit.shutdown_errors,
            exit.cleanup.as_ref().map(|cleanup| cleanup.status()),
        );
        stdout_eof.unwrap().unwrap();
        assert!(!String::from_utf8_lossy(&actual_stdout).contains("\"type\":\"result\""));
        let mut actual_stderr = Vec::new();
        let stderr_eof = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            stderr_reader.read_to_end(&mut actual_stderr),
        )
        .await;
        assert!(
            stderr_eof.is_ok(),
            "stderr did not close after headless returned; shutdown={:?}, shutdown_errors={:?}, retained_cleanup={:?}",
            exit.shutdown,
            exit.shutdown_errors,
            exit.cleanup.as_ref().map(|cleanup| cleanup.status()),
        );
        stderr_eof.unwrap().unwrap();
        assert_eq!(actual_stderr, b"\npolicyHelpers.linux\n");
    }

    #[tokio::test]
    async fn embedded_argument_diagnostics_match_frozen_native_process_bytes() {
        use tokio::io::AsyncReadExt;
        let captures: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../scripts/tests/headless-fixtures/native-2.1.293-parser-probes.json"
        ))
        .unwrap();
        for (case, options) in [
            (
                "probe-parser-partial-json",
                HeadlessOptions {
                    output_format: OutputFormat::Json,
                    include_partial_messages: true,
                    ..Default::default()
                },
            ),
            (
                "probe-parser-replay-text",
                HeadlessOptions {
                    replay_user_messages: true,
                    ..Default::default()
                },
            ),
            (
                "probe-parser-sdk-json",
                HeadlessOptions {
                    input_format: InputFormat::StreamJson,
                    output_format: OutputFormat::Json,
                    ..Default::default()
                },
            ),
        ] {
            let (stdout, mut stdout_reader) = tokio::io::duplex(1024);
            let (stderr, mut stderr_reader) = tokio::io::duplex(1024);
            let exit = run(
                HeadlessConfig {
                    desktop: crate::desktop::DesktopConfig::default(),
                    options,
                    session_start: SessionStart::New,
                },
                Arc::new(Host),
                HeadlessIo::new(tokio::io::empty(), stdout, stderr),
                HeadlessSignals::default(),
            )
            .await;
            let mut actual_stdout = Vec::new();
            let mut actual_stderr = Vec::new();
            stdout_reader.read_to_end(&mut actual_stdout).await.unwrap();
            stderr_reader.read_to_end(&mut actual_stderr).await.unwrap();
            for native in captures["cases"][case].as_array().unwrap() {
                assert_eq!(
                    actual_stdout,
                    native["stdout"].as_str().unwrap().as_bytes(),
                    "{case}"
                );
                assert_eq!(
                    actual_stderr,
                    native["stderr"].as_str().unwrap().as_bytes(),
                    "{case}"
                );
                assert_eq!(
                    exit.code as i64,
                    native["observation"]["exit"]["code"].as_i64().unwrap()
                );
            }
            assert_eq!(exit.execution, HeadlessExecutionStatus::NotStarted);
        }
    }

    #[tokio::test]
    async fn terminate_unblocks_text_input_before_runtime_build() {
        let (peer, input) = tokio::io::duplex(1024);
        let (sender, signals) = HeadlessSignals::channel();
        sender
            .send(HeadlessSignal::Terminate { signal: 15 })
            .unwrap();
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            run(
                HeadlessConfig {
                    desktop: crate::desktop::DesktopConfig::default(),
                    options: HeadlessOptions::default(),
                    session_start: SessionStart::New,
                },
                Arc::new(Host),
                HeadlessIo {
                    input: Box::pin(input),
                    input_is_terminal: false,
                    stdout: io::Output::new(tokio::io::sink()),
                    stderr: io::Output::new(tokio::io::sink()),
                },
                signals,
            ),
        )
        .await
        .unwrap();
        assert_eq!(outcome.code, 143);
        assert_eq!(
            outcome.reason,
            HeadlessExitReason::Terminated { signal: 15 }
        );
        assert_eq!(outcome.shutdown, HeadlessShutdownStatus::NotStarted);
        drop(peer);
    }

    #[test]
    fn dropping_the_waiter_requests_owned_shutdown() {
        let token = CancellationToken::new();
        let guard = CancelWaiterOnDrop(token.clone());
        assert!(!token.is_cancelled());
        drop(guard);
        assert!(token.is_cancelled());
    }

    struct BrokenWriter;
    impl tokio::io::AsyncWrite for BrokenWriter {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            _: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "diagnostic receiver closed",
            )))
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn diagnostic_delivery_failure_is_distinct_from_execution() {
        let outcome = run(
            HeadlessConfig {
                desktop: crate::desktop::DesktopConfig::default(),
                options: HeadlessOptions {
                    output_format: OutputFormat::StreamJson,
                    ..Default::default()
                },
                session_start: SessionStart::New,
            },
            Arc::new(Host),
            HeadlessIo {
                input: Box::pin(tokio::io::empty()),
                input_is_terminal: false,
                stdout: io::Output::new(tokio::io::sink()),
                stderr: io::Output::new(BrokenWriter),
            },
            HeadlessSignals::default(),
        )
        .await;
        assert_eq!(outcome.code, 1);
        assert_eq!(outcome.execution, HeadlessExecutionStatus::NotStarted);
        assert_eq!(outcome.shutdown, HeadlessShutdownStatus::NotStarted);
        assert_eq!(outcome.delivery, HeadlessDeliveryStatus::Failed);
        assert_eq!(outcome.delivery_errors, vec!["diagnostic receiver closed"]);
    }

    #[tokio::test]
    async fn desktop_diagnostic_adapter_uses_injected_bytes_and_retains_write_failures() {
        use tokio::io::AsyncReadExt;
        let (writer, mut reader) = tokio::io::duplex(128);
        let diagnostic = HeadlessDesktopDiagnostics(io::Output::new(writer));
        crate::desktop::DesktopDiagnosticSink::stderr_line(&diagnostic, "startup diagnostic").await;
        let mut bytes = vec![0; b"startup diagnostic\n".len()];
        reader.read_exact(&mut bytes).await.unwrap();
        assert_eq!(bytes, b"startup diagnostic\n");
        let output = io::Output::new(BrokenWriter);
        crate::desktop::DesktopDiagnosticSink::stderr_line(
            &HeadlessDesktopDiagnostics(output.clone()),
            "startup diagnostic",
        )
        .await;
        assert_eq!(
            output.error().unwrap().message,
            "diagnostic receiver closed"
        );
    }

    #[tokio::test]
    async fn terminate_unblocks_a_full_diagnostic_pipe() {
        let (stderr, mut peer) = tokio::io::duplex(1);
        let (sender, signals) = HeadlessSignals::channel();
        let task = tokio::spawn(run(
            HeadlessConfig {
                desktop: crate::desktop::DesktopConfig::default(),
                options: HeadlessOptions {
                    output_format: OutputFormat::StreamJson,
                    ..Default::default()
                },
                session_start: SessionStart::New,
            },
            Arc::new(Host),
            HeadlessIo::new(tokio::io::empty(), tokio::io::sink(), stderr),
            signals,
        ));
        use tokio::io::AsyncReadExt;
        peer.read_u8().await.unwrap();
        sender
            .send(HeadlessSignal::Terminate { signal: 15 })
            .unwrap();
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome.code, 143);
        assert_eq!(
            outcome.reason,
            HeadlessExitReason::Terminated { signal: 15 }
        );
        assert_eq!(outcome.delivery, HeadlessDeliveryStatus::Failed);
        assert_eq!(outcome.shutdown, HeadlessShutdownStatus::NotStarted);
    }

    #[tokio::test(start_paused = true)]
    async fn print_interrupt_bounds_blocked_delivery_without_changing_native_exit_zero() {
        let (stderr, mut peer) = tokio::io::duplex(1);
        let (sender, signals) = HeadlessSignals::channel();
        let task = tokio::spawn(run(
            HeadlessConfig {
                desktop: crate::desktop::DesktopConfig::default(),
                options: HeadlessOptions {
                    output_format: OutputFormat::StreamJson,
                    ..Default::default()
                },
                session_start: SessionStart::New,
            },
            Arc::new(Host),
            HeadlessIo::new(tokio::io::empty(), tokio::io::sink(), stderr),
            signals,
        ));
        use tokio::io::AsyncReadExt;
        peer.read_u8().await.unwrap();
        sender.send(HeadlessSignal::Interrupt).unwrap();
        tokio::task::yield_now().await;
        tokio::time::advance(std::time::Duration::from_millis(1999)).await;
        assert!(
            !task.is_finished(),
            "print interruption permits the native two-second drain"
        );
        tokio::time::advance(std::time::Duration::from_millis(1)).await;
        let outcome = task.await.unwrap();
        assert_eq!(outcome.code, 0);
        assert_eq!(outcome.reason, HeadlessExitReason::Interrupted);
        assert_eq!(outcome.execution, HeadlessExecutionStatus::NotStarted);
        assert_eq!(outcome.delivery, HeadlessDeliveryStatus::Failed);
        assert_eq!(outcome.shutdown, HeadlessShutdownStatus::NotStarted);
    }
}
