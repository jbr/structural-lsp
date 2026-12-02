//! Process and worker startup. The owned child guard also covers failed thread creation.
use super::*;

pub(super) fn spawn(
    command: &str,
    args: &[String],
    env: &std::collections::HashMap<std::ffi::OsString, std::ffi::OsString>,
    settings: Settings,
    policy: Box<dyn ReadinessPolicy>,
    mut spawn_thread: impl FnMut(&str, Box<dyn FnOnce() + Send>) -> std::io::Result<JoinHandle<()>>,
) -> Result<ServerHandle> {
    let label = std::iter::once(command)
        .chain(args.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ");
    let mut child =
        OwnedChild::spawn(command, args, env).with_context(|| format!("spawning `{label}`"))?;
    let (stdin, stdout, stderr) = child.pipes()?;
    let mut log = settings.log.clone();
    if log.server.is_empty() {
        log.server = command.to_string();
    }

    let (inbox_tx, inbox_rx) = mpsc::sync_channel::<OwnerMsg>(settings.inbound_cap);
    let (commands_tx, commands_rx) = mpsc::sync_channel::<Command>(settings.command_cap);
    let (writer_tx, writer_rx) = mpsc::sync_channel::<WriterJob>(settings.writer_cap);
    let terminate = Arc::new(AtomicBool::new(false));
    let force = Arc::new(AtomicBool::new(false));
    let writer_terminating = Arc::new(AtomicBool::new(false));

    let spawned = (|| -> Result<(JoinHandle<()>, JoinHandle<()>)> {
        // Detached: its handle is dropped here and nothing joins it. The
        // thread ends at the end of the server's stderr, and a descendant
        // that left the server's process group and still holds the write
        // end can delay that indefinitely; a teardown or a drop that waited
        // on it would wait with it, where shutdown is bounded by the grace
        // window (docs/shutdown.md). It holds only the pipe and the sink.
        drop(
            spawn_thread(
                "lsp-stderr",
                Box::new(move || stderr_loop(BufReader::new(stderr), log)),
            )
            .context("spawning stderr thread")?,
        );
        let reader = spawn_thread(
            "lsp-reader",
            Box::new({
                let inbox = inbox_tx.clone();
                move || reader_loop(BufReader::new(stdout), inbox)
            }),
        )
        .context("spawning reader thread")?;
        let writer = spawn_thread(
            "lsp-writer",
            Box::new({
                let inbox = inbox_tx.clone();
                let terminating = Arc::clone(&writer_terminating);
                move || writer_loop(stdin, writer_rx, terminating, inbox)
            }),
        )
        .context("spawning writer thread")?;
        Ok((reader, writer))
    })();
    let (reader, writer) = match spawned {
        Ok(threads) => threads,
        Err(error) => {
            child.kill_and_reap();
            return Err(error);
        }
    };

    let command_cap = settings.command_cap;
    let progress = ProgressTokens::new(
        settings.progress_token_cap,
        settings.progress_create_is_work,
    );
    let owner = Owner {
        label: label.clone(),
        settings,
        policy,
        child,
        inbox: inbox_rx,
        commands: commands_rx,
        writer_tx: Some(writer_tx),
        writer: Some(writer),
        reader: Some(reader),
        terminate: Arc::clone(&terminate),
        force: Arc::clone(&force),
        writer_terminating,
        next_id: 1,
        pending: HashMap::new(),
        waiters: Vec::new(),
        deferred: Vec::new(),
        generation: 0,
        reasked: 0,
        watched_files: None,
        writes: HashMap::new(),
        next_write: 0,
        progress,
        events: VecDeque::new(),
        last_incoming: None,
        last_summary: None,
        workspace_folders: Value::Null,
        failed: None,
        shutting_down: None,
        shutdown_acknowledged: false,
        probe_outstanding: false,
        debug: wire_debug_enabled(),
    };
    let owner = spawn_thread("lsp-owner", Box::new(move || owner.run()))
        .context("spawning owner thread")?;

    Ok(ServerHandle {
        label,
        command_cap,
        inbox: inbox_tx,
        commands: commands_tx,
        terminate,
        force,
        owner: Some(owner),
    })
}
