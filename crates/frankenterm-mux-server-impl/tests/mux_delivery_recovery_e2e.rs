//! End-to-end verification for `Dicklesworthstone/frankenterm#165`:
//! Distinguish queued, written, applied, durable, and unresolved mux delivery
//! across boundary interruptions, redirty + dropped-wake + slow-client
//! reconnect, and mixed model-only / partial live guardian recovery, emitting
//! validated `ft.mux-delivery-trace.v1` fixtures for `#163`.

#![cfg(unix)]

use codec::{
    DecodedPdu, InputSerial, Pdu, ReliableKeyEventRejectionV1, ReliablePaneRegistrationIdentityV1,
    ReliablePaneWriteOutcomeV1, ReliablePaneWriteRejectionV1, ReliablePaneWriteV1, RenderApplicationKind, RenderApplicationNack, RenderApplicationNackReason,
    RenderApplicationObservedState, RenderApplicationOutcome, RenderApplicationResult,
    RenderApplicationUpdate, SetClientId,
};
use frankenterm_core::mux_delivery::{
    DeliveryAckStage, DeliveryAuthorityEnvelope, DeliveryOrderedOffsets,
    GuardianAdoptionCandidate, GuardianCandidateStatus, MUX_DELIVERY_TRACE_SCHEMA_VERSION,
    MuxDeliveryTraceEventKind, MuxDeliveryTraceFixture, MuxDeliveryTraceInvariants,
    MuxDeliveryTraceRecorder, OutstandingRenderObligation, ReconciledClientFocus,
    ReconciledInputObligation, RecoveryClientFocusEntry, RestoredPaneDisposition,
    StaleRegistrationReason, UnresolvedInputObligation, UnresolvedInputReason,
    reconcile_mixed_recovery,
};
use frankenterm_core::mux_recovery_image::{
    CheckpointAuthority, MuxRecoveryImage, RecoveryGuardianPublication,
    RecoveryImageGenerationMeta, RecoveryObjectRef,
};
use frankenterm_core::runtime_async::{CompatRuntime, RuntimeBuilder};
use frankenterm_core::session_restore::{
    WholeMuxRecoveryVerifier, WholeMuxTrustedIdentityConfig, semantic_object_id_from_str,
};
use frankenterm_core::snapshot_publication::{
    GenerationRootPublishRequest, RecoveryObjectPayload, SnapshotPublicationStore,
};
use frankenterm_core::snapshot_representation::{
    ObjectMetadata, RecoveryKey, RecoveryObjectKind, RepresentationConfig, encode_recovery_object,
};
use frankenterm_mux_server_impl::delivery_ledger::DirtyOutcome;
use frankenterm_mux_server_impl::guardian_proxy::restore_mixed_topology_with_reconciliation;
use frankenterm_mux_server_impl::sessionhandler::{
    PduSender, SessionHandler, TransactionalRenderDeliveryConfig,
};
use mux::Mux;
use mux::client::ClientId;
use mux::domain::{Domain, LocalDomain};
use mux::guardian_input_journal::{
    GuardianInputDisposition, GuardianInputJournal, GuardianInputJournalLimits,
    GuardianInputTransaction, GuardianInputWriteResult, begin_guardian_input_transaction,
    commit_guardian_input_outcome,
};
use mux::guardian_output_journal::GuardianOutputCipher;
use mux::guardian_protocol::{
    AuthenticatedGuardianRequest, GuardianEffectOutcome, GuardianOperation, GuardianProtocolState,
    GuardianReply, GuardianRequestEnvelope, GuardianRequestHeader, GuardianSecret,
    GuardianSpawnPayload, InputEffectState, decode_guardian_request, encode_guardian_request,
};
use mux::pane::Pane;
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use uuid::Uuid;
use wezterm_term::TerminalSize;
use wezterm_term::terminalstate::checkpoint::TerminalCheckpointLimits;

static E2E_GLOBAL_LOCK: StdMutex<()> = StdMutex::new(());

fn test_secret() -> GuardianSecret {
    GuardianSecret::from_bytes([0x6b; 32]).expect("valid test guardian secret")
}

fn auth_guardian_request(envelope: &GuardianRequestEnvelope) -> AuthenticatedGuardianRequest {
    let secret = test_secret();
    let frame = encode_guardian_request(&secret, envelope).expect("encode guardian frame");
    decode_guardian_request(&secret, &frame).expect("decode guardian frame")
}

fn guardian_request(
    operation: GuardianOperation,
    guardian: Uuid,
    mux_id: Uuid,
    request_id: Uuid,
    pane_id: Option<Uuid>,
    generation: u64,
    sequence: u64,
    effect_id: Option<Uuid>,
    payload: &[u8],
) -> GuardianRequestEnvelope {
    GuardianRequestEnvelope::new(
        GuardianRequestHeader::new(
            operation, guardian, mux_id, request_id, pane_id, generation, sequence, effect_id,
            payload,
        ),
        payload.to_vec(),
    )
}

fn wait_for_file(path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for independent PTY observer ready file {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn read_new_pty_bytes(
    transcript_path: &Path,
    observed_offset: &mut usize,
    expected_min_bytes: usize,
) -> Vec<u8> {
    let wait = if expected_min_bytes > 0 {
        Duration::from_secs(2)
    } else {
        Duration::from_millis(60)
    };
    let deadline = Instant::now() + wait;
    loop {
        let data = std::fs::read(transcript_path).unwrap_or_default();
        if data.len() >= *observed_offset + expected_min_bytes && expected_min_bytes > 0 {
            let new_bytes = data[*observed_offset..].to_vec();
            *observed_offset = data.len();
            return new_bytes;
        }
        if Instant::now() >= deadline {
            let new_bytes = if data.len() > *observed_offset {
                data[*observed_offset..].to_vec()
            } else {
                Vec::new()
            };
            *observed_offset = data.len();
            return new_bytes;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn capturing_sender() -> (PduSender, Arc<StdMutex<Vec<DecodedPdu>>>) {
    let captured = Arc::new(StdMutex::new(Vec::new()));
    let sink = Arc::clone(&captured);
    let sender = PduSender::new(move |decoded, _class| {
        sink.lock().unwrap().push(decoded);
        Ok(())
    });
    (sender, captured)
}

fn wire_roundtrip_pdu(pdu: &Pdu, serial: u64) -> DecodedPdu {
    let mut wire = Vec::new();
    pdu.encode(&mut wire, serial)
        .expect("wire encode should succeed");
    let mut cursor = std::io::Cursor::new(wire);
    Pdu::decode(&mut cursor).expect("wire decode should succeed")
}

fn spawn_real_shell_pane(
    mux: &Arc<Mux>,
    domain: &Arc<dyn Domain>,
    window_id: mux::window::WindowId,
    executor: &promise::spawn::SimpleExecutor,
    initial_marker: &str,
) -> (Arc<mux::tab::Tab>, Arc<dyn Pane>) {
    let runtime = RuntimeBuilder::current_thread().build().unwrap();
    let script = format!(
        r#"/bin/stty -echo || exit 1; printf '%s\r\n' '{initial_marker}'; while IFS= read -r line; do printf 'ECHO:%s\r\n' "$line"; done"#
    );
    let command = config::Config::default()
        .build_prog(
            Some(vec![
                std::ffi::OsStr::new("/bin/sh"),
                std::ffi::OsStr::new("-c"),
                std::ffi::OsStr::new(&script),
            ]),
            None,
            None,
        )
        .unwrap();
    let tab = runtime
        .block_on(domain.spawn(
            mux,
            TerminalSize {
                rows: 24,
                cols: 80,
                pixel_width: 640,
                pixel_height: 384,
                dpi: 96,
            },
            Some(command),
            None,
            window_id,
        ))
        .unwrap();
    let pane = tab.get_active_pane().unwrap();
    wait_for_pane_text(&pane, executor, initial_marker);
    (tab, pane)
}

fn pane_visible_text(pane: &Arc<dyn Pane>) -> String {
    let dims = pane.get_dimensions();
    let (_, lines) =
        pane.get_lines(dims.physical_top..dims.physical_top + dims.viewport_rows as isize);
    lines
        .iter()
        .map(|line| line.as_str().into_owned())
        .collect::<Vec<_>>()
        .join("\n")
}

fn wait_for_pane_text(
    pane: &Arc<dyn Pane>,
    executor: &promise::spawn::SimpleExecutor,
    needle: &str,
) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        while executor.try_tick().unwrap() {}
        if pane_visible_text(pane).contains(needle) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for '{needle}' in pane text:\n{}",
            pane_visible_text(pane)
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Acceptance Test #1:
/// Interrupt enqueue, write, application, journal sync and reply boundaries.
/// Check reported disposition against an independent OS PTY and durable history,
/// including partial writes.
#[test]
fn e2e_boundary_interruptions_match_independent_pty_and_durable_history_including_partial_writes() {
    let _serial = E2E_GLOBAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let executor = promise::spawn::SimpleExecutor::new();

    // 1. Create a REAL raw OS PTY pair with an independent child observer
    //    attached to the slave PTY that writes every byte crossing the kernel
    //    PTY boundary verbatim to an on-disk transcript (zero unsafe code).
    let pty_pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 640,
            pixel_height: 384,
        })
        .expect("open real OS PTY pair");
    let mut pty_master_writer = pty_pair.master.take_writer().expect("take PTY writer");
    let pty_obs_dir = tempfile::tempdir().expect("tempdir for independent OS PTY observer");
    let pty_transcript_path = pty_obs_dir.path().join("pty_slave_transcript.bin");
    let pty_ready_path = pty_obs_dir.path().join("pty_ready");
    let mut observer_cmd = CommandBuilder::new("/bin/sh");
    observer_cmd.arg("-c");
    observer_cmd.arg(
        r#"stty raw -echo 2>/dev/null || /bin/stty raw -echo || exit 1; : > "$1"; : > "$2"; exec dd bs=1 >> "$1" 2>/dev/null"#,
    );
    observer_cmd.arg("pty-observer");
    observer_cmd.arg(&pty_transcript_path);
    observer_cmd.arg(&pty_ready_path);
    let mut observer_child = pty_pair
        .slave
        .spawn_command(observer_cmd)
        .expect("spawn independent OS PTY slave observer");
    drop(pty_pair.slave);
    wait_for_file(&pty_ready_path, Duration::from_secs(5));
    let mut observed_pty_offset: usize = 0;

    // 2. Create a REAL encrypted durable GuardianInputJournal + GuardianProtocolState.
    let guardian_id = Uuid::from_bytes([0x11; 16]);
    let mux_incarnation_uuid = Uuid::from_bytes([0x22; 16]);
    let durable_pane_id = Uuid::from_bytes([0x33; 16]);
    let mut protocol = GuardianProtocolState::new(guardian_id).expect("init guardian protocol");
    let spawn_payload = GuardianSpawnPayload::new(
        CommandBuilder::new("/bin/sh"),
        PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 640,
            pixel_height: 384,
        },
    )
    .expect("spawn payload")
    .encode()
    .expect("encode spawn payload");
    let spawn = auth_guardian_request(&guardian_request(
        GuardianOperation::Spawn,
        guardian_id,
        mux_incarnation_uuid,
        Uuid::from_bytes([0x04; 16]),
        Some(durable_pane_id),
        0,
        0,
        Some(Uuid::from_bytes([0x05; 16])),
        &spawn_payload,
    ));
    protocol
        .apply_effect_transactionally(&spawn, |_| {
            GuardianEffectOutcome::<std::convert::Infallible>::Applied
        })
        .expect("spawn in guardian protocol");
    let claim = auth_guardian_request(&guardian_request(
        GuardianOperation::Claim,
        guardian_id,
        mux_incarnation_uuid,
        Uuid::from_bytes([0x06; 16]),
        Some(durable_pane_id),
        0,
        0,
        Some(Uuid::from_bytes([0x07; 16])),
        b"",
    ));
    protocol
        .apply_effect_transactionally(&claim, |_| {
            GuardianEffectOutcome::<std::convert::Infallible>::Applied
        })
        .expect("claim in guardian protocol");

    let journal_dir = tempfile::tempdir().expect("tempdir for durable input journal");
    let journal_path = journal_dir.path().join("pane-input.journal");
    let journal_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&journal_path)
        .expect("create private journal file");
    let cipher = GuardianOutputCipher::try_from_key_slice(&[0x73; 32]).expect("cipher");
    let mut journal = GuardianInputJournal::create(
        journal_file,
        durable_pane_id,
        guardian_id,
        cipher.clone(),
        GuardianInputJournalLimits::default(),
    )
    .expect("create durable input journal");
    journal
        .sync_parent_directory_and_activate(&std::fs::File::open(journal_dir.path()).unwrap())
        .expect("activate durable journal");

    // 3. Real Mux + SessionHandler for testing real enqueue/application/reply
    //    boundaries alongside the durable journal and independent OS PTY.
    let domain: Arc<dyn Domain> = Arc::new(LocalDomain::new("boundary-test").unwrap());
    let mux = Arc::new(Mux::new(Some(Arc::clone(&domain))));
    let window = mux.new_empty_window(None, None);
    let (_tab, shell_pane) = spawn_real_shell_pane(&mux, &domain, *window, &executor, "INIT_OK");
    let shell_pane_id = shell_pane.pane_id();
    let pane_reg = mux
        .capture_current_pane(shell_pane_id)
        .expect("live pane registration");
    let (incarnation, initial_rev) = mux.topology_snapshot_authority().unwrap();
    let (sender, captured) = capturing_sender();
    let mut handler = SessionHandler::new_for_mux(sender, Arc::clone(&mux)).unwrap();
    let client_id = Arc::new(ClientId::new());
    handler.process_one(DecodedPdu {
        serial: 1,
        pdu: Pdu::SetClientId(SetClientId {
            client_id: (*client_id).clone(),
            is_proxy: false,
        }),
    });
    while executor.try_tick().unwrap() {}
    captured.lock().unwrap().clear();

    let mut trace = MuxDeliveryTraceRecorder::new(
        "e2e-boundary-interruptions-v1",
        "Interrupt enqueue, write (including partial), application, journal sync, and reply boundaries",
        incarnation.as_bytes(),
        initial_rev.get(),
    );
    let topology_stream_hex = hex::encode(handler.topology_stream_id().as_bytes());
    let make_env = |stage, offsets: DeliveryOrderedOffsets, pane_id| DeliveryAuthorityEnvelope {
        session_incarnation: hex::encode(incarnation.as_bytes()),
        topology_stream_id: Some(topology_stream_hex.clone()),
        topology_revision: mux
            .topology_snapshot_authority()
            .map(|(_, rev)| rev.get())
            .unwrap_or(initial_rev.get()),
        pane_id,
        pane_uuid: Some(durable_pane_id.to_string()),
        pane_registration: Some(hex::encode(pane_reg.wire_identity())),
        ordered_offsets: offsets,
        stage,
    };

    // === BOUNDARY 1: INTERRUPTED ENQUEUE ===
    // Submit ReliablePaneWriteV1 with a STALE/wrong pane registration so it is
    // rejected at enqueue admission before touching the PTY or durable journal.
    handler.process_one(DecodedPdu {
        serial: 10,
        pdu: Pdu::ReliablePaneWriteV1(ReliablePaneWriteV1 {
            pane_id: shell_pane_id,
            pane_registration: Some(ReliablePaneRegistrationIdentityV1::from_bytes([0xff; 16])),
            input_serial: InputSerial::from_millis_since_epoch(1),
            data: b"MUST_NOT_ENQUEUE".to_vec(),
        }),
    });
    while executor.try_tick().unwrap() {}
    let enqueue_reply = captured.lock().unwrap().pop().expect("enqueue rejection");
    assert!(matches!(
        enqueue_reply.pdu,
        Pdu::ReliablePaneWriteV1Response(ref resp)
            if matches!(
                resp.outcome,
                ReliablePaneWriteOutcomeV1::Rejected(ReliablePaneWriteRejectionV1::Input(
                    ReliableKeyEventRejectionV1::PaneRegistrationMismatch
                ))
            )
    ));
    assert!(
        read_new_pty_bytes(&pty_transcript_path, &mut observed_pty_offset, 0).is_empty(),
        "interrupted enqueue must write 0 bytes to independent PTY"
    );
    assert_eq!(
        journal.record_count(),
        0,
        "interrupted enqueue must not persist journal records"
    );
    trace
        .record(
            make_env(
                DeliveryAckStage::KnownNotApplied,
                DeliveryOrderedOffsets {
                    input_serial: Some(1),
                    input_bytes_requested: Some(16),
                    input_bytes_applied: Some(0),
                    ..Default::default()
                },
                shell_pane_id,
            ),
            MuxDeliveryTraceEventKind::InputBoundaryInterrupted {
                boundary: "enqueue".into(),
            },
            "rejected_stale_registration_zero_effect",
            Some(b""),
            Some("empty".into()),
            Some(0),
            Some(64),
            false,
            false,
            None,
        )
        .unwrap();

    // === BOUNDARY 2: INTERRUPTED WRITE (PARTIAL WRITE k=4 OF N=10) ===
    // Write exactly 4 of 10 bytes to the real OS PTY via GuardianInputWritePermit,
    // persist DurablePrefix(4), and prove exact retry returns DurablePrefix(4)
    // without writing any duplicate bytes to the independent OS PTY!
    let partial_payload = b"PARTIAL_OK";
    let partial_effect_id = Uuid::from_bytes([0xa1; 16]);
    let partial_req = auth_guardian_request(&guardian_request(
        GuardianOperation::Input,
        guardian_id,
        mux_incarnation_uuid,
        Uuid::from_bytes([0xb1; 16]),
        Some(durable_pane_id),
        1,
        1,
        Some(partial_effect_id),
        partial_payload,
    ));
    let partial_permit = match begin_guardian_input_transaction(&mut protocol, &mut journal, &partial_req)
        .expect("begin partial write transaction")
    {
        GuardianInputTransaction::WriteAuthorized {
            accepted_reply,
            permit,
        } => {
            assert!(matches!(
                accepted_reply,
                GuardianReply::InputReceipt {
                    state: InputEffectState::AcceptedNotDurable,
                    ..
                }
            ));
            permit
        }
        GuardianInputTransaction::Reconciled(_) => panic!("expected fresh write permit"),
    };
    let partial_outcome = partial_permit.write_once_with(partial_payload, |bytes| {
        // Real partial write to the OS PTY master fd: only first 4 bytes succeed.
        pty_master_writer
            .write_all(&bytes[..4])
            .expect("write partial prefix to real OS PTY");
        pty_master_writer.flush().expect("flush real OS PTY");
        GuardianInputWriteResult::Applied(4)
    });
    assert_eq!(
        partial_outcome.disposition(),
        Some(GuardianInputDisposition::DurablePrefix { applied_bytes: 4 })
    );
    let partial_completion =
        commit_guardian_input_outcome(&mut journal, partial_outcome).expect("commit partial prefix");
    let partial_reply = partial_completion
        .reconcile_protocol(&mut protocol)
        .expect("reconcile partial prefix");
    assert!(matches!(
        partial_reply,
        GuardianReply::InputReceipt {
            state: InputEffectState::DurablePrefix { applied_bytes: 4 },
            ..
        }
    ));
    // Independent OS PTY check: EXACTLY 4 bytes ("PART") observed!
    let observed_pty_partial =
        read_new_pty_bytes(&pty_transcript_path, &mut observed_pty_offset, 4);
    assert_eq!(observed_pty_partial, b"PART");
    // Retry identical request -> reconciled to DurablePrefix(4), ZERO extra PTY writes!
    match begin_guardian_input_transaction(&mut protocol, &mut journal, &partial_req)
        .expect("retry partial write must reconcile")
    {
        GuardianInputTransaction::Reconciled(GuardianReply::InputReceipt {
            state: InputEffectState::DurablePrefix { applied_bytes: 4 },
            ..
        }) => {}
        other => panic!("expected reconciled DurablePrefix(4), got {other:?}"),
    }
    assert!(
        read_new_pty_bytes(&pty_transcript_path, &mut observed_pty_offset, 0).is_empty(),
        "retrying partial write must NEVER write duplicate bytes to PTY"
    );
    trace
        .record(
            make_env(
                DeliveryAckStage::Durable,
                DeliveryOrderedOffsets {
                    input_serial: Some(2),
                    input_bytes_requested: Some(10),
                    input_bytes_applied: Some(4),
                    journal_sequence: Some(journal.record_count()),
                    ..Default::default()
                },
                shell_pane_id,
            ),
            MuxDeliveryTraceEventKind::InputPtyWriteObserved,
            "durable_prefix_4_of_10",
            Some(&observed_pty_partial),
            Some("durable_prefix(4)".into()),
            Some(0),
            Some(64),
            false,
            false,
            None,
        )
        .unwrap();
    trace
        .record(
            make_env(
                DeliveryAckStage::Durable,
                DeliveryOrderedOffsets {
                    input_serial: Some(2),
                    input_bytes_requested: Some(10),
                    input_bytes_applied: Some(4),
                    journal_sequence: Some(journal.record_count()),
                    ..Default::default()
                },
                shell_pane_id,
            ),
            MuxDeliveryTraceEventKind::InputRetryReconciled,
            "duplicate_applied_prefix_4_zero_retransmit",
            Some(b""),
            Some("durable_prefix(4)".into()),
            Some(0),
            Some(64),
            false,
            false,
            None,
        )
        .unwrap();

    // === BOUNDARY 3: INTERRUPTED APPLICATION BOUNDARY ===
    // Activate live transactional render delivery, queue RenderApplicationUpdate
    // (`DeliveryAckStage::Queued`), interrupt BEFORE client applies by sending
    // a retriable NACK (`ApplicationFailure { stage: Commit }`), and prove
    // server stage stays `Queued` (NEVER `Applied`) until client retries & ACKs.
    let conn_id = handler
        .enable_transactional_render_delivery(TransactionalRenderDeliveryConfig::default())
        .expect("enable transactional render delivery");
    handler
        .mark_pane_render_dirty(shell_pane_id, false)
        .expect("mark pane dirty");
    let first_id = handler
        .pump_transactional_render_delivery()
        .expect("pump initial snapshot")
        .expect("initial snapshot emitted");
    let status_after_enqueue = handler.render_delivery_status().unwrap();
    assert_eq!(
        status_after_enqueue.in_flight_stage,
        Some(DeliveryAckStage::Queued),
        "enqueue MUST report Queued, NEVER Applied"
    );
    let queued_pdu = captured.lock().unwrap().pop().expect("queued update");
    let wire_update = match wire_roundtrip_pdu(&queued_pdu.pdu, queued_pdu.serial).pdu {
        Pdu::RenderApplicationUpdate(u) => u,
        other => panic!("expected RenderApplicationUpdate, got {other:?}"),
    };
    assert_eq!(wire_update.identity, first_id);
    assert_eq!(wire_update.connection_identity, conn_id);
    trace
        .record(
            make_env(
                DeliveryAckStage::Queued,
                DeliveryOrderedOffsets {
                    render_generation: Some(first_id.token.render_generation),
                    render_state_sequence: Some(first_id.resulting_state.state_sequence),
                    scheduler_sequence: Some(first_id.token.scheduler_sequence),
                    attempt: Some(first_id.token.attempt),
                    ..Default::default()
                },
                shell_pane_id,
            ),
            MuxDeliveryTraceEventKind::RenderUpdateQueued,
            "enqueued_awaiting_renderer_apply",
            None,
            None,
            Some(1),
            Some(65),
            false,
            false,
            None,
        )
        .unwrap();

    // Interrupt application boundary with a commit-stage NACK:
    let nack = RenderApplicationResult {
        identity: first_id,
        outcome: RenderApplicationOutcome::Nack(RenderApplicationNack {
            reason: RenderApplicationNackReason::ApplicationFailure {
                stage: codec::RenderApplicationStage::Commit,
            },
            observed_state: RenderApplicationObservedState::NotApplicable,
        }),
        connection_identity: conn_id,
    };
    handler.process_one(wire_roundtrip_pdu(&Pdu::RenderApplicationResult(nack), 20));
    captured.lock().unwrap().clear();
    let status_after_nack = handler.render_delivery_status().unwrap();
    assert_ne!(
        status_after_nack
            .last_stage_by_pane
            .get(&shell_pane_id)
            .map(|(_, stage)| *stage),
        Some(DeliveryAckStage::Applied),
        "interrupted application boundary must NOT advance to Applied"
    );
    // Retry attempt 2 and now ACK cleanly -> advances to Applied!
    let retry_id = handler
        .pump_transactional_render_delivery()
        .expect("pump retry attempt")
        .expect("retry update emitted");
    assert_eq!(retry_id.token.attempt, first_id.token.attempt + 1);
    let _ = captured.lock().unwrap().pop().unwrap();
    let ack = RenderApplicationResult {
        identity: retry_id,
        outcome: RenderApplicationOutcome::Applied {
            applied_state: retry_id.resulting_state,
        },
        connection_identity: conn_id,
    };
    handler.process_one(wire_roundtrip_pdu(&Pdu::RenderApplicationResult(ack), 21));
    captured.lock().unwrap().clear();
    assert_eq!(
        handler
            .render_delivery_status()
            .unwrap()
            .last_stage_by_pane
            .get(&shell_pane_id)
            .map(|(_, stage)| *stage),
        Some(DeliveryAckStage::Applied),
        "only valid RenderApplicationResult(Applied) advances stage to Applied"
    );
    trace
        .record(
            make_env(
                DeliveryAckStage::Applied,
                DeliveryOrderedOffsets {
                    render_generation: Some(retry_id.token.render_generation),
                    render_state_sequence: Some(retry_id.resulting_state.state_sequence),
                    scheduler_sequence: Some(retry_id.token.scheduler_sequence),
                    attempt: Some(retry_id.token.attempt),
                    ..Default::default()
                },
                shell_pane_id,
            ),
            MuxDeliveryTraceEventKind::RenderApplicationApplied,
            "renderer_applied_after_retry",
            None,
            None,
            Some(0),
            Some(65),
            false,
            false,
            None,
        )
        .unwrap();

    // === BOUNDARY 4: INTERRUPTED JOURNAL SYNC (AFTER PTY WRITE) ===
    // Persist Intent + AcceptedNotDurable, write real bytes ("SYNC_CUT") to the
    // OS PTY, then interrupt BEFORE terminal journal sync commits!
    // Reopening the durable journal from disk MUST show AcceptedNotDurable
    // (NOT DurableFull, NOT KnownNotApplied) and forbid blind replay!
    let sync_cut_payload = b"SYNC_CUT";
    let sync_cut_effect = Uuid::from_bytes([0xa2; 16]);
    let sync_cut_req = auth_guardian_request(&guardian_request(
        GuardianOperation::Input,
        guardian_id,
        mux_incarnation_uuid,
        Uuid::from_bytes([0xb2; 16]),
        Some(durable_pane_id),
        1,
        2,
        Some(sync_cut_effect),
        sync_cut_payload,
    ));
    let sync_cut_permit =
        match begin_guardian_input_transaction(&mut protocol, &mut journal, &sync_cut_req)
            .expect("begin sync-cut transaction")
        {
            GuardianInputTransaction::WriteAuthorized { permit, .. } => permit,
            GuardianInputTransaction::Reconciled(_) => panic!("expected fresh permit"),
        };
    let sync_cut_outcome = sync_cut_permit.write_once_with(sync_cut_payload, |bytes| {
        pty_master_writer
            .write_all(bytes)
            .expect("write SYNC_CUT to real OS PTY");
        pty_master_writer.flush().expect("flush real OS PTY");
        // Simulate transport/journal-sync cut after bytes entered PTY:
        GuardianInputWriteResult::Indeterminate
    });
    assert!(
        commit_guardian_input_outcome(&mut journal, sync_cut_outcome).is_err(),
        "indeterminate outcome after PTY write must NOT commit DurableFull"
    );
    // Independent OS PTY observed the bytes, while durable journal stopped at
    // AcceptedNotDurable (must stay Unresolved, NEVER blindly replayed!).
    let observed_pty_sync_cut =
        read_new_pty_bytes(&pty_transcript_path, &mut observed_pty_offset, 8);
    assert_eq!(
        observed_pty_sync_cut,
        b"SYNC_CUT",
        "independent PTY transcript={:?} offset={} child={:?}",
        std::fs::read(&pty_transcript_path),
        observed_pty_offset,
        observer_child.try_wait()
    );

    // Reopen durable journal from disk independently to verify durable history!
    let reopened_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&journal_path)
        .expect("reopen durable journal");
    let reopened = GuardianInputJournal::open(
        reopened_file,
        durable_pane_id,
        guardian_id,
        cipher,
        GuardianInputJournalLimits::default(),
    )
    .expect("scan durable journal after sync cut");
    assert_eq!(
        reopened.effect(partial_effect_id).unwrap().disposition(),
        GuardianInputDisposition::DurablePrefix { applied_bytes: 4 }
    );
    assert_eq!(
        reopened.effect(sync_cut_effect).unwrap().disposition(),
        GuardianInputDisposition::AcceptedNotDurable
    );
    assert_eq!(
        reopened
            .effect(sync_cut_effect)
            .unwrap()
            .disposition()
            .recovery_protocol_state(),
        InputEffectState::AcceptedNotDurable,
        "interrupted journal sync must stay AcceptedNotDurable (unresolved), never replayable"
    );
    // Retrying sync_cut_req against protocol + live journal MUST NOT grant a new write permit!
    match begin_guardian_input_transaction(&mut protocol, &mut journal, &sync_cut_req)
        .expect("retry after sync cut reconciles without write permit")
    {
        GuardianInputTransaction::Reconciled(GuardianReply::InputReceipt {
            state: InputEffectState::AcceptedNotDurable,
            ..
        }) => {}
        other => panic!("must preserve AcceptedNotDurable without minting new write permit; got {other:?}"),
    }
    assert!(
        read_new_pty_bytes(&pty_transcript_path, &mut observed_pty_offset, 0).is_empty(),
        "interrupted journal sync retry must NOT replay SYNC_CUT"
    );
    trace
        .record(
            make_env(
                DeliveryAckStage::Unresolved,
                DeliveryOrderedOffsets {
                    input_serial: Some(3),
                    input_bytes_requested: Some(8),
                    input_bytes_applied: None,
                    journal_sequence: Some(reopened.record_count()),
                    ..Default::default()
                },
                shell_pane_id,
            ),
            MuxDeliveryTraceEventKind::InputBoundaryInterrupted {
                boundary: "journal_sync".into(),
            },
            "indeterminate_accepted_not_durable_fence_retained",
            Some(&observed_pty_sync_cut),
            Some("accepted_not_durable".into()),
            Some(0),
            Some(64),
            false,
            false,
            None,
        )
        .unwrap();

    // === BOUNDARY 5: INTERRUPTED REPLY BOUNDARY (AFTER PTY WRITE + DURABLE SYNC) ===
    // Use real SessionHandler::ReliablePaneWriteV1 + real shell pane PTY:
    // commit the write, drop the first reply frame before client receives it,
    // resend the exact same (pane_registration, input_serial, payload), and
    // verify duplicate receipt with ZERO duplicate echo on the real shell PTY!
    let reply_lost_data = b"ONCE_ONLY_MARKER\n".to_vec();
    let reliable_req = ReliablePaneWriteV1 {
        pane_id: shell_pane_id,
        pane_registration: Some(ReliablePaneRegistrationIdentityV1::from_bytes(
            pane_reg.wire_identity(),
        )),
        input_serial: InputSerial::from_millis_since_epoch(10),
        data: reply_lost_data.clone(),
    };
    handler.process_one(DecodedPdu {
        serial: 30,
        pdu: Pdu::ReliablePaneWriteV1(reliable_req.clone()),
    });
    while executor.try_tick().unwrap() {}
    // Drop the server's first reply (simulating reply-boundary interruption)!
    let dropped_first_reply = captured
        .lock()
        .unwrap()
        .drain(..)
        .find(|pdu| pdu.serial == 30)
        .expect("server produced first reply before simulated drop");
    assert!(matches!(
        dropped_first_reply.pdu,
        Pdu::ReliablePaneWriteV1Response(ref resp)
            if matches!(resp.outcome, ReliablePaneWriteOutcomeV1::AppliedPrefix { bytes } if bytes == reply_lost_data.len() as u32)
    ));
    wait_for_pane_text(&shell_pane, &executor, "ECHO:ONCE_ONLY_MARKER");

    // Client retries identical ReliablePaneWriteV1 after losing the reply:
    handler.process_one(DecodedPdu {
        serial: 31,
        pdu: Pdu::ReliablePaneWriteV1(reliable_req),
    });
    while executor.try_tick().unwrap() {}
    let retry_reply = captured
        .lock()
        .unwrap()
        .drain(..)
        .find(|pdu| pdu.serial == 31)
        .expect("server answered exact retry");
    assert!(
        matches!(
            retry_reply.pdu,
            Pdu::ReliablePaneWriteV1Response(ref resp)
                if matches!(
                    resp.outcome,
                    ReliablePaneWriteOutcomeV1::DuplicateAppliedPrefix { bytes }
                        if bytes == reply_lost_data.len() as u32
                )
        ),
        "lost-reply retry must return DuplicateAppliedPrefix, got {:?}",
        retry_reply.pdu
    );
    // Give the real shell time to echo if a duplicate write had occurred, then
    // verify the marker appeared EXACTLY ONCE in the real PTY output!
    std::thread::sleep(Duration::from_millis(40));
    while executor.try_tick().unwrap() {}
    let final_shell_text = pane_visible_text(&shell_pane);
    assert_eq!(
        final_shell_text.matches("ECHO:ONCE_ONLY_MARKER").count(),
        1,
        "lost-reply retry must never duplicate input in the real PTY:\n{final_shell_text}"
    );
    trace
        .record(
            make_env(
                DeliveryAckStage::Durable,
                DeliveryOrderedOffsets {
                    input_serial: Some(10),
                    input_bytes_requested: Some(reply_lost_data.len() as u32),
                    input_bytes_applied: Some(reply_lost_data.len() as u32),
                    ..Default::default()
                },
                shell_pane_id,
            ),
            MuxDeliveryTraceEventKind::InputBoundaryInterrupted {
                boundary: "reply".into(),
            },
            "reply_lost_retry_returned_duplicate_applied_prefix",
            Some(&reply_lost_data),
            Some("durable_full".into()),
            Some(0),
            Some(64),
            false,
            false,
            None,
        )
        .unwrap();

    // Validate the emitted portable differential trace fixture for #163!
    let fixture = trace
        .finish(MuxDeliveryTraceInvariants {
            no_duplicate_input_bytes: true,
            no_blind_replay_of_unresolved: true,
            bounded_queue_respected: true,
            eventual_render_converged: true,
            no_false_live_state: true,
            ..Default::default()
        })
        .expect("boundary trace fixture must validate cleanly");
    assert_eq!(fixture.schema_version, MUX_DELIVERY_TRACE_SCHEMA_VERSION);
    let json = fixture.to_canonical_json().unwrap();
    let roundtrip = MuxDeliveryTraceFixture::from_json_validated(&json).unwrap();
    assert_eq!(roundtrip, fixture);

    let _ = observer_child.kill();
    let _ = observer_child.wait();
    drop(handler);
    shell_pane.kill();
    mux.remove_pane(shell_pane_id);
    drop(window);
    drop(mux);
    while executor.try_tick().unwrap() {}
}

/// Acceptance Test #2:
/// Redirty a row during delivery, drop a wake and reconnect a slow client.
/// Verify eventual correct output, bounded buffering and no lost obligations.
#[test]
fn e2e_redirty_during_delivery_drop_wake_and_slow_client_reconnect_converge_bounded() {
    let _serial = E2E_GLOBAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let executor = promise::spawn::SimpleExecutor::new();
    let domain: Arc<dyn Domain> = Arc::new(LocalDomain::new("redirty-slow-client").unwrap());
    let mux = Arc::new(Mux::new(Some(Arc::clone(&domain))));
    let window = mux.new_empty_window(None, None);

    // Spawn 3 real OS PTY panes to also exercise bounded pane_limit=2 -> ResyncAll escalation!
    let (_tab1, pane1) = spawn_real_shell_pane(&mux, &domain, *window, &executor, "ROW_ONE");
    let (_tab2, pane2) = spawn_real_shell_pane(&mux, &domain, *window, &executor, "PANE2_INIT");
    let (_tab3, pane3) = spawn_real_shell_pane(&mux, &domain, *window, &executor, "PANE3_INIT");
    let p1_id = pane1.pane_id();
    let p2_id = pane2.pane_id();
    let p3_id = pane3.pane_id();

    let (incarnation, rev0) = mux.topology_snapshot_authority().unwrap();
    let trace = Arc::new(StdMutex::new(MuxDeliveryTraceRecorder::new(
        "e2e-redirty-drop-wake-slow-reconnect-v1",
        "Redirty during delivery, dropped wake, bounded pane_limit escalation, and slow-client reconnect",
        incarnation.as_bytes(),
        rev0.get(),
    )));

    // Connection #1 with tight bounded pane_limit=2 and controllable slow-client fault!
    let fail_outbound = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fail_flag = Arc::clone(&fail_outbound);
    let captured_c1 = Arc::new(StdMutex::new(Vec::<DecodedPdu>::new()));
    let sink_c1 = Arc::clone(&captured_c1);
    let sender_c1 = PduSender::new(move |decoded, _class| {
        if fail_flag.load(std::sync::atomic::Ordering::Acquire) {
            anyhow::bail!("slow client outbound queue saturated; disconnecting generation 1");
        }
        sink_c1.lock().unwrap().push(decoded);
        Ok(())
    });

    let mut handler1 = SessionHandler::new_for_mux(sender_c1, Arc::clone(&mux)).unwrap();
    let conn1 = handler1
        .enable_transactional_render_delivery(TransactionalRenderDeliveryConfig {
            connection_generation: 1,
            pane_limit: 2,
            max_attempts: 4,
            retry_deadline_millis: 5_000,
        })
        .expect("enable transactional delivery on connection 1");
    handler1.attach_delivery_trace_recorder(Arc::clone(&trace));

    // Step 1: Mark pane1 dirty and pump Update #1 (Snapshot carrying ROW_ONE).
    assert_eq!(
        handler1.mark_pane_render_dirty(p1_id, false).unwrap(),
        DirtyOutcome::BecameDirty
    );
    let id1 = handler1
        .pump_transactional_render_delivery()
        .unwrap()
        .expect("update 1 emitted");
    assert_eq!(id1.kind, RenderApplicationKind::Snapshot);
    assert_eq!(
        handler1.render_delivery_status().unwrap().in_flight_stage,
        Some(DeliveryAckStage::Queued)
    );
    let update1 = match wire_roundtrip_pdu(&captured_c1.lock().unwrap().pop().unwrap().pdu, 0).pdu {
        Pdu::RenderApplicationUpdate(u) => u,
        other => panic!("expected RenderApplicationUpdate, got {other:?}"),
    };
    let update1_text = render_update_text(&update1);
    assert!(
        update1_text.contains("ROW_ONE"),
        "update1 must contain ROW_ONE, got: {update1_text}"
    );

    // Step 2: REDIRTY THE SAME ROW DURING IN-FLIGHT DELIVERY + DROP THE WAKE!
    {
        let mut writer = pane1.writer();
        writeln!(writer, "ROW_TWO_REDIRTY").unwrap();
        writer.flush().unwrap();
    }
    wait_for_pane_text(&pane1, &executor, "ECHO:ROW_TWO_REDIRTY");
    let redirty_outcome = handler1.mark_pane_render_dirty(p1_id, true).unwrap();
    assert_eq!(
        redirty_outcome,
        DirtyOutcome::MarkedInFlightRedirty,
        "redirtying while in-flight must set MarkedInFlightRedirty even with dropped wake"
    );
    assert_eq!(
        handler1.render_delivery_status().unwrap().dropped_wake_count,
        1
    );
    // Bounded single-in-flight coordinator MUST NOT emit a second update before ACK!
    assert_eq!(
        handler1.pump_transactional_render_delivery().unwrap(),
        None
    );

    // Step 3: Client ACKs Update #1 -> server advances Update #1 to Applied AND
    // automatically re-queues the redirtied pane1 despite the dropped wake!
    handler1.process_one(wire_roundtrip_pdu(
        &Pdu::RenderApplicationResult(RenderApplicationResult {
            identity: id1,
            outcome: RenderApplicationOutcome::Applied {
                applied_state: id1.resulting_state,
            },
            connection_identity: conn1,
        }),
        101,
    ));
    captured_c1.lock().unwrap().clear();

    // Pump again -> Update #2 (Delta carrying ROW_TWO_REDIRTY) is emitted!
    let id2 = handler1
        .pump_transactional_render_delivery()
        .unwrap()
        .expect("redirtied obligation must survive dropped wake and be claimed");
    assert_eq!(id2.kind, RenderApplicationKind::Delta);
    assert_eq!(id2.base_state, Some(id1.resulting_state));
    let update2 = match wire_roundtrip_pdu(&captured_c1.lock().unwrap().pop().unwrap().pdu, 0).pdu {
        Pdu::RenderApplicationUpdate(u) => u,
        other => panic!("expected Delta RenderApplicationUpdate, got {other:?}"),
    };
    let update2_text = render_update_text(&update2);
    assert!(
        update2_text.contains("ECHO:ROW_TWO_REDIRTY"),
        "update2 must carry redirtied row text, got: {update2_text}"
    );
    handler1.process_one(wire_roundtrip_pdu(
        &Pdu::RenderApplicationResult(RenderApplicationResult {
            identity: id2,
            outcome: RenderApplicationOutcome::Applied {
                applied_state: id2.resulting_state,
            },
            connection_identity: conn1,
        }),
        102,
    ));
    captured_c1.lock().unwrap().clear();

    // Step 4: Bounded buffering check — dirtying 3 panes with pane_limit=2 MUST
    // escalate cleanly to ResyncAll without exceeding tracked pane limit!
    assert_eq!(
        handler1.mark_pane_render_dirty(p2_id, false).unwrap(),
        DirtyOutcome::BecameDirty
    );
    assert_eq!(
        handler1.mark_pane_render_dirty(p3_id, false).unwrap(),
        DirtyOutcome::EscalatedToResyncAll
    );
    assert_eq!(
        handler1.render_delivery_status().unwrap().ledger_counters.overflows,
        1
    );

    // Step 5: SLOW CLIENT SATURATION + DISCONNECT BEFORE ACK!
    {
        let mut writer = pane1.writer();
        writeln!(writer, "ROW_THREE_SLOW_DISCONNECT").unwrap();
        writer.flush().unwrap();
    }
    wait_for_pane_text(&pane1, &executor, "ECHO:ROW_THREE_SLOW_DISCONNECT");
    fail_outbound.store(true, std::sync::atomic::Ordering::Release);
    let slow_err = handler1.pump_transactional_render_delivery();
    assert!(
        slow_err.is_err(),
        "saturated slow client outbound queue must fail loudly and close generation 1"
    );
    assert!(
        handler1.render_delivery_status().unwrap().is_closed,
        "generation 1 must close cleanly after slow-client disconnect"
    );
    drop(handler1);

    // More output arrives while slow client is disconnected:
    {
        let mut writer = pane1.writer();
        writeln!(writer, "ROW_FOUR_AFTER_RECONNECT").unwrap();
        writer.flush().unwrap();
    }
    wait_for_pane_text(&pane1, &executor, "ECHO:ROW_FOUR_AFTER_RECONNECT");

    // Step 6: SLOW CLIENT RECONNECTS ON FRESH GENERATION 2 (NEW STREAM ID)!
    let (sender_c2, captured_c2) = capturing_sender();
    let mut handler2 = SessionHandler::new_for_mux(sender_c2, Arc::clone(&mux)).unwrap();
    let conn2 = handler2
        .enable_transactional_render_delivery(TransactionalRenderDeliveryConfig {
            connection_generation: 2,
            pane_limit: 2,
            max_attempts: 4,
            retry_deadline_millis: 5_000,
        })
        .expect("enable transactional delivery on reconnect generation 2");
    assert_ne!(conn2.stream_id, conn1.stream_id);
    assert_eq!(conn2.session_incarnation, conn1.session_incarnation);
    handler2.attach_delivery_trace_recorder(Arc::clone(&trace));

    handler2.mark_pane_render_dirty(p1_id, false).unwrap();
    let reconnect_id = handler2
        .pump_transactional_render_delivery()
        .unwrap()
        .expect("reconnect snapshot emitted");
    assert_eq!(
        reconnect_id.kind,
        RenderApplicationKind::Snapshot,
        "reconnected slow client must receive an authoritative Snapshot"
    );
    assert_eq!(reconnect_id.base_state, None);
    let reconnect_update =
        match wire_roundtrip_pdu(&captured_c2.lock().unwrap().pop().unwrap().pdu, 0).pdu {
            Pdu::RenderApplicationUpdate(u) => u,
            other => panic!("expected Snapshot RenderApplicationUpdate, got {other:?}"),
        };
    let reconnect_text = render_update_text(&reconnect_update);
    for expected in [
        "ROW_ONE",
        "ECHO:ROW_TWO_REDIRTY",
        "ECHO:ROW_THREE_SLOW_DISCONNECT",
        "ECHO:ROW_FOUR_AFTER_RECONNECT",
    ] {
        assert!(
            reconnect_text.contains(expected),
            "reconnected snapshot missing '{expected}':\n{reconnect_text}"
        );
    }

    // Stale ACK from generation 1 MUST be rejected on generation 2!
    let stale_gen1_ack = RenderApplicationResult {
        identity: id2,
        outcome: RenderApplicationOutcome::Applied {
            applied_state: id2.resulting_state,
        },
        connection_identity: conn1,
    };
    handler2.process_one(wire_roundtrip_pdu(
        &Pdu::RenderApplicationResult(stale_gen1_ack),
        201,
    ));
    let stale_reply = captured_c2.lock().unwrap().pop().unwrap();
    assert!(
        matches!(stale_reply.pdu, Pdu::ErrorResponse(_)),
        "generation-1 ACK on generation-2 connection must fail closed: {:?}",
        stale_reply.pdu
    );
    assert_eq!(
        handler2.render_delivery_status().unwrap().in_flight_stage,
        Some(DeliveryAckStage::Queued),
        "stale ACK must not settle generation-2 in-flight update"
    );

    // Valid generation-2 ACK converges cleanly to Applied!
    handler2.process_one(wire_roundtrip_pdu(
        &Pdu::RenderApplicationResult(RenderApplicationResult {
            identity: reconnect_id,
            outcome: RenderApplicationOutcome::Applied {
                applied_state: reconnect_id.resulting_state,
            },
            connection_identity: conn2,
        }),
        202,
    ));
    assert_eq!(
        handler2
            .render_delivery_status()
            .unwrap()
            .last_stage_by_pane
            .get(&p1_id)
            .map(|(_, stage)| *stage),
        Some(DeliveryAckStage::Applied)
    );

    drop(handler2);
    let recorder = Arc::try_unwrap(trace)
        .expect("sole trace owner")
        .into_inner()
        .unwrap();
    let fixture = recorder
        .finish(MuxDeliveryTraceInvariants {
            no_duplicate_input_bytes: true,
            no_blind_replay_of_unresolved: true,
            bounded_queue_respected: true,
            eventual_render_converged: true,
            no_false_live_state: true,
            ..Default::default()
        })
        .expect("redirty + drop-wake + slow-reconnect trace must validate");
    assert!(
        fixture
            .events
            .iter()
            .any(|event| event.wake_dropped
                && event.kind == MuxDeliveryTraceEventKind::RenderWakeDropped)
    );
    assert!(
        fixture
            .events
            .iter()
            .any(|event| event.kind == MuxDeliveryTraceEventKind::SlowClientDisconnected)
    );
    assert!(
        fixture
            .events
            .iter()
            .any(|event| event.authority.stage == DeliveryAckStage::Applied)
    );

    for pane in [pane1, pane2, pane3] {
        let id = pane.pane_id();
        pane.kill();
        mux.remove_pane(id);
    }
    drop(window);
    drop(mux);
    while executor.try_tick().unwrap() {}
}

fn render_update_text(update: &RenderApplicationUpdate) -> String {
    let mut parts = Vec::new();
    for (_row, line) in update.surface.bonus_lines.lines() {
        parts.push(line.as_str().into_owned());
    }
    parts.join("\n")
}

/// Acceptance Test #3:
/// Mix model-only restore with partial live adoption and stale registrations.
/// Refuse false live state and preserve window layout, per-client focus and
/// unresolved entries.
#[test]
fn e2e_mixed_model_only_partial_live_adoption_stale_registrations_preserve_layout_focus_unresolved()
{
    let _serial = E2E_GLOBAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let executor = promise::spawn::SimpleExecutor::new();
    let limits = TerminalCheckpointLimits::default();

    // 1. Build a REAL source Mux with 2 windows, 3 tabs, split layout, and real
    //    OS PTY panes with distinct terminal content!
    let domain: Arc<dyn Domain> = Arc::new(LocalDomain::new("mixed-src-local").unwrap());
    let source_mux = Arc::new(Mux::new(Some(Arc::clone(&domain))));
    let win1 = source_mux.new_empty_window(Some("work".into()), None);
    let win2 = source_mux.new_empty_window(Some("ops".into()), None);

    let (tab1, pane1) =
        spawn_real_shell_pane(&source_mux, &domain, *win1, &executor, "MODEL_ONLY_PANE_1");
    let (tab2, pane2) =
        spawn_real_shell_pane(&source_mux, &domain, *win1, &executor, "GUARDIAN_PANE_2");
    let (_tab3, pane3) =
        spawn_real_shell_pane(&source_mux, &domain, *win2, &executor, "STALE_GUARDIAN_PANE_3");
    let p1 = pane1.pane_id();
    let p2 = pane2.pane_id();
    let p3 = pane3.pane_id();
    let _ = (&tab1, &tab2);

    // 2. Register 3 distinct clients with distinct workspaces & per-client focus:
    //    - client_a -> focused on pane2 (valid registration)
    //    - client_b -> focused on pane1 (valid model-only focus)
    //    - client_c -> focused on pane3 (we will tamper its registration wire ID to simulate stale focus!)
    let client_a = Arc::new(ClientId::new());
    let client_b = Arc::new(ClientId::new());
    let client_c = Arc::new(ClientId::new());
    for (client, ws, target_pane) in [
        (&client_a, "work", p2),
        (&client_b, "work", p1),
        (&client_c, "ops", p3),
    ] {
        source_mux.register_client(Arc::clone(client));
        source_mux.set_active_workspace_for_client(client, ws);
        assert!(source_mux.record_focus_for_client(client, target_pane));
    }

    // Snapshot real per-client focus from source_mux!
    let raw_focus = source_mux.snapshot_client_focus_bindings();
    assert_eq!(raw_focus.len(), 3);
    let mut client_identities: HashMap<String, Arc<ClientId>> = HashMap::new();
    let client_a_key = format!("client-a-{}-{}", client_a.pid, client_a.id);
    let client_b_key = format!("client-b-{}-{}", client_b.pid, client_b.id);
    let client_c_key = format!("client-c-{}-{}", client_c.pid, client_c.id);
    client_identities.insert(client_a_key.clone(), Arc::clone(&client_a));
    client_identities.insert(client_b_key.clone(), Arc::clone(&client_b));
    client_identities.insert(client_c_key.clone(), Arc::clone(&client_c));

    // 3. Capture real coherent topology + real terminal checkpoints from source_mux.
    let topology = source_mux
        .capture_topology_coherent(Default::default())
        .expect("capture coherent source topology");
    let key = Arc::new(RecoveryKey::from_bytes([0x61; 32]).expect("valid test recovery key"));
    let timestamp = 1_770_000_000_000_u64;
    let rep_cfg = RepresentationConfig::default();

    let mut parser_acks = HashMap::new();
    let mut object_refs = HashMap::new();
    let mut encrypted_objects = Vec::new();

    for pane in [&pane1, &pane2, &pane3] {
        let pane_id = pane.pane_id();
        let ack = source_mux
            .capture_pane_model_checkpoint(pane_id, limits, Duration::from_secs(5), || false)
            .expect("capture real terminal checkpoint");
        let payload = ack.terminal_checkpoint.canonical_payload();
        let object_id = format!("pane-ckpt-{pane_id}");
        let obj_semantic = semantic_object_id_from_str(&object_id);
        let encoded = encode_recovery_object(
            payload,
            ObjectMetadata::single(
                obj_semantic,
                RecoveryObjectKind::TerminalCheckpoint,
                1,
                None,
                timestamp,
            ),
            &key,
            Some(&rep_cfg),
        )
        .expect("encrypt terminal checkpoint")
        .to_bytes()
        .expect("serialize terminal checkpoint object");
        let digest: [u8; 32] = Sha256::digest(&encoded).into();
        object_refs.insert(
            pane_id,
            RecoveryObjectRef {
                object_id: object_id.clone(),
                byte_length: encoded.len() as u64,
                payload_digest: digest,
                schema_version: 3,
            },
        );
        encrypted_objects.push((object_id, digest, encoded));
        parser_acks.insert(pane_id, ack);
    }

    let ack_refs: HashMap<usize, &mux::ModelParserCheckpointAck> = parser_acks
        .iter()
        .map(|(&id, ack)| (id, ack))
        .collect();
    let image = MuxRecoveryImage::from_mux_captured(
        RecoveryImageGenerationMeta {
            generation: 1,
            predecessor_digest: None,
            created_at_epoch_ms: timestamp,
            ft_version: config::wezterm_version().to_owned(),
            session_id: "mixed-recovery-e2e".into(),
        },
        &topology,
        &ack_refs,
        &object_refs,
    )
    .expect("construct canonical MuxRecoveryImage");

    // Build a mixed-authority image (pane1=ModelOnly, pane2/pane3=Guardian)
    // to verify BOTH:
    //   (a) WholeMuxRecoveryVerifier::new_production rejects unproved forged
    //       CheckpointAuthority::Guardian fail-closed (no fabricated live leases),
    //   (b) reconcile_mixed_recovery reconciles mixed ModelOnly + partial live
    //       Guardian adoption + stale registrations + orphan candidates cleanly!
    let guardian_id = Uuid::from_bytes([0xaa; 16]);
    let source_mux_uuid = Uuid::parse_str(&image.header.mux_incarnation_id).unwrap();
    let mut mixed_image = image.clone();
    for pane in &mut mixed_image.panes {
        if pane.pane_id == p2 || pane.pane_id == p3 {
            pane.checkpoint.authority = CheckpointAuthority::Guardian {
                guardian_generation: if pane.pane_id == p2 { 2 } else { 4 },
                publication: RecoveryGuardianPublication {
                    guardian_incarnation: guardian_id,
                    mux_incarnation: source_mux_uuid,
                    effect_id: Uuid::new_v4(),
                    checkpoint_identity: [0xc1; 32],
                    output_boundary_identity: [0xb1; 32],
                },
                catalog_generation: 5,
            };
        }
    }
    mixed_image.image_digest = mixed_image.compute_digest().unwrap();
    mixed_image.validate().unwrap();

    // 4. Publish encrypted checkpoints into a REAL SnapshotPublicationStore
    //    and verify via WholeMuxRecoveryVerifier::new_production!
    let tmp_parent = std::fs::canonicalize(std::env::temp_dir()).unwrap();
    let store_dir = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(tmp_parent)
        .unwrap();
    let store = SnapshotPublicationStore::open(store_dir.path(), Default::default()).unwrap();
    for (object_id, digest, ciphertext) in encrypted_objects {
        store
            .publish_object(&RecoveryObjectPayload {
                object_id,
                expected_sha256: hex::encode(digest),
                ciphertext_bytes: ciphertext,
            })
            .unwrap();
    }
    let root_id = [0x64; 32];
    let verifier = WholeMuxRecoveryVerifier::new_production(
        Arc::clone(&key),
        WholeMuxTrustedIdentityConfig::new(root_id).with_session_id("mixed-recovery-e2e"),
    );

    // (a) Unproved forged Guardian authority in a manifest MUST fail verification!
    let forged_manifest_bytes = encode_recovery_object(
        &mixed_image.to_canonical_json().unwrap(),
        ObjectMetadata::single(
            root_id,
            RecoveryObjectKind::WholeMuxImage,
            1,
            None,
            timestamp,
        ),
        &key,
        Some(&rep_cfg),
    )
    .unwrap()
    .to_bytes()
    .expect("serialize forged guardian manifest");
    assert!(
        store
            .publish_generation_root(
                &GenerationRootPublishRequest {
                    generation: 1,
                    publisher_id: "mixed-recovery-e2e-forged".into(),
                    predecessor: None,
                    manifest_bytes: forged_manifest_bytes,
                    created_at_ms: timestamp,
                },
                &verifier,
            )
            .is_err(),
        "production verifier must reject unproved Guardian authority fail-closed"
    );

    // (b) Publish the authentic ModelOnly image verified by AEAD + WholeMuxRecoveryVerifier.
    let manifest_bytes = encode_recovery_object(
        &image.to_canonical_json().unwrap(),
        ObjectMetadata::single(
            root_id,
            RecoveryObjectKind::WholeMuxImage,
            1,
            None,
            timestamp,
        ),
        &key,
        Some(&rep_cfg),
    )
    .unwrap()
    .to_bytes()
    .expect("serialize manifest recovery object");
    store
        .publish_generation_root(
            &GenerationRootPublishRequest {
                generation: 1,
                publisher_id: "mixed-recovery-e2e".into(),
                predecessor: None,
                manifest_bytes,
                created_at_ms: timestamp,
            },
            &verifier,
        )
        .unwrap();
    let validated = store
        .select_verified_roots(&verifier)
        .unwrap()
        .current
        .expect("verified recovery root");

    // 5. Build mixed adoption candidates, per-client focus (with 1 stale registration),
    //    unresolved input entries, and an un-ACKed render obligation!
    let p1_meta = image.find_pane(p1).unwrap();
    let p2_meta = image.find_pane(p2).unwrap();
    let p3_meta = image.find_pane(p3).unwrap();

    let extra_candidates = vec![
        // Forged attempt to adopt ModelOnly pane1 as live -> MUST BE REFUSED!
        GuardianAdoptionCandidate {
            pane_id: p1,
            pane_uuid: p1_meta.pane_uuid.clone(),
            observed_registration: Some(hex::encode(p1_meta.checkpoint.registration_wire_identity)),
            observed_mux_incarnation: Some(image.header.mux_incarnation_id.clone()),
            observed_guardian_incarnation: Some(guardian_id.to_string()),
            observed_guardian_generation: Some(1),
            output_watermark_bytes: 64,
            status: GuardianCandidateStatus::LiveClaimedBySuccessor,
        },
        // Partial live adoption candidate for Guardian pane2 (authenticated metadata).
        GuardianAdoptionCandidate {
            pane_id: p2,
            pane_uuid: p2_meta.pane_uuid.clone(),
            observed_registration: Some(hex::encode(p2_meta.checkpoint.registration_wire_identity)),
            observed_mux_incarnation: Some(image.header.mux_incarnation_id.clone()),
            observed_guardian_incarnation: Some(guardian_id.to_string()),
            observed_guardian_generation: Some(2),
            output_watermark_bytes: 512,
            status: GuardianCandidateStatus::LiveClaimedBySuccessor,
        },
        // Stale registration wire identity for Guardian pane3 -> MUST BE REFUSED!
        GuardianAdoptionCandidate {
            pane_id: p3,
            pane_uuid: p3_meta.pane_uuid.clone(),
            observed_registration: Some(hex::encode([0xde; 16])),
            observed_mux_incarnation: Some(image.header.mux_incarnation_id.clone()),
            observed_guardian_incarnation: Some(guardian_id.to_string()),
            observed_guardian_generation: Some(4),
            output_watermark_bytes: 256,
            status: GuardianCandidateStatus::LiveClaimedBySuccessor,
        },
        // Orphan unknown candidate not in recovery image -> MUST BE REFUSED!
        GuardianAdoptionCandidate {
            pane_id: 9999,
            pane_uuid: Uuid::from_bytes([0x99; 16]).to_string(),
            observed_registration: Some(hex::encode([0x99; 16])),
            observed_mux_incarnation: None,
            observed_guardian_incarnation: None,
            observed_guardian_generation: Some(1),
            output_watermark_bytes: 0,
            status: GuardianCandidateStatus::LiveClaimedBySuccessor,
        },
    ];

    let client_focus = vec![
        RecoveryClientFocusEntry {
            client_id: client_a_key.clone(),
            active_workspace: "work".into(),
            focused_window_id: Some(*win1),
            focused_tab_id: None,
            focused_pane_id: Some(p2),
            focused_pane_uuid: Some(p2_meta.pane_uuid.clone()),
            focused_pane_registration: Some(hex::encode(
                p2_meta.checkpoint.registration_wire_identity,
            )),
        },
        RecoveryClientFocusEntry {
            client_id: client_b_key.clone(),
            active_workspace: "work".into(),
            focused_window_id: Some(*win1),
            focused_tab_id: None,
            focused_pane_id: Some(p1),
            focused_pane_uuid: Some(p1_meta.pane_uuid.clone()),
            focused_pane_registration: Some(hex::encode(
                p1_meta.checkpoint.registration_wire_identity,
            )),
        },
        // Stale focus registration for client_c -> MUST BE FENCED!
        RecoveryClientFocusEntry {
            client_id: client_c_key.clone(),
            active_workspace: "ops".into(),
            focused_window_id: Some(*win2),
            focused_tab_id: None,
            focused_pane_id: Some(p3),
            focused_pane_uuid: Some(p3_meta.pane_uuid.clone()),
            focused_pane_registration: Some(hex::encode([0xba; 16])),
        },
    ];

    let unresolved_payload = b"DO_NOT_REPLAY_UNRESOLVED";
    let unresolved_digest: [u8; 32] = Sha256::digest(unresolved_payload).into();
    let durable_prefix_payload = b"PREFIX_ALREADY_DURABLE";
    let durable_prefix_digest: [u8; 32] = Sha256::digest(durable_prefix_payload).into();
    let unresolved_inputs = vec![
        UnresolvedInputObligation {
            client_id: client_a_key.clone(),
            pane_id: p2,
            pane_uuid: p2_meta.pane_uuid.clone(),
            pane_registration: hex::encode(p2_meta.checkpoint.registration_wire_identity),
            input_serial: 42,
            requested_bytes: unresolved_payload.len() as u32,
            applied_prefix_bytes: None,
            payload_sha256_hex: Some(hex::encode(unresolved_digest)),
            stage: DeliveryAckStage::Unresolved,
            reason: UnresolvedInputReason::AcceptedNotDurableFence,
            replay_permitted: false,
        },
        UnresolvedInputObligation {
            client_id: client_b_key.clone(),
            pane_id: p1,
            pane_uuid: p1_meta.pane_uuid.clone(),
            pane_registration: hex::encode(p1_meta.checkpoint.registration_wire_identity),
            input_serial: 41,
            requested_bytes: durable_prefix_payload.len() as u32,
            applied_prefix_bytes: Some(6),
            payload_sha256_hex: Some(hex::encode(durable_prefix_digest)),
            stage: DeliveryAckStage::Durable,
            reason: UnresolvedInputReason::ReplyLostAfterWrite,
            replay_permitted: false,
        },
    ];

    let outstanding_renders = vec![OutstandingRenderObligation {
        session_incarnation: hex::encode(source_mux_uuid.as_bytes()),
        topology_stream_id: hex::encode([0x77; 16]),
        topology_revision: topology.topology_revision.get(),
        pane_id: p2,
        pane_uuid: Some(p2_meta.pane_uuid.clone()),
        render_generation: 1,
        attempt: 1,
        base_state_sequence: Some(1),
        resulting_state_sequence: 5,
        stage: DeliveryAckStage::Queued,
        redirtied_in_flight: true,
        pending_alerts: 1,
    }];

    // 6. Execute mixed recovery onto a FRESH target Mux (new MuxSessionIncarnation)!
    let target_mux = Arc::new(Mux::new(None));
    let (target_incarnation, _) = target_mux.topology_snapshot_authority().unwrap();

    // First verify pure mixed-authority reconciliation (ModelOnly p1 + live
    // Guardian p2 + stale Guardian p3 + orphan 9999 + stale focus + unresolved):
    let mixed_rec = reconcile_mixed_recovery(
        &mixed_image,
        &Uuid::from_bytes(target_incarnation.as_bytes()).to_string(),
        true,
        &extra_candidates,
        &client_focus,
        &unresolved_inputs,
        &outstanding_renders,
    )
    .expect("mixed authority reconciliation must succeed");
    assert_eq!(mixed_rec.live_adopted_count(), 1);
    assert_eq!(mixed_rec.non_live_count(), 2);
    assert_eq!(
        mixed_rec
            .panes
            .iter()
            .find(|e| e.pane_id == p1)
            .unwrap()
            .disposition,
        RestoredPaneDisposition::RefusedStaleRegistration {
            reason: StaleRegistrationReason::ModelOnlyPaneCannotAdoptLive
        }
    );
    assert_eq!(
        mixed_rec
            .panes
            .iter()
            .find(|e| e.pane_id == p2)
            .unwrap()
            .disposition,
        RestoredPaneDisposition::LiveAdopted {
            guardian_generation: 2,
            output_watermark_bytes: 512,
        }
    );
    assert_eq!(
        mixed_rec
            .panes
            .iter()
            .find(|e| e.pane_id == p3)
            .unwrap()
            .disposition,
        RestoredPaneDisposition::RefusedStaleRegistration {
            reason: StaleRegistrationReason::RegistrationWireIdentityMismatch
        }
    );
    assert_eq!(
        mixed_rec.refused_orphan_candidates,
        vec![(9999, StaleRegistrationReason::UnknownAdoptionCandidate)]
    );

    // Now execute real end-to-end restore onto target_mux using the verified
    // ModelOnly recovery root + extra stale adoption attempts + focus + inputs:
    let restored = restore_mixed_topology_with_reconciliation(
        Arc::clone(&target_mux),
        validated,
        None,
        &extra_candidates,
        &client_focus,
        &client_identities,
        &unresolved_inputs,
        &outstanding_renders,
        limits,
        &frankenterm_core::cx::Cx::for_testing(),
        Duration::from_secs(10),
    )
    .expect("mixed recovery must publish layout, focus, and quarantined inputs cleanly");

    // On the verified ModelOnly root, ALL 3 live-adoption attempts MUST be
    // refused as ModelOnlyPaneCannotAdoptLive (zero false live state) and
    // orphan 9999 must be rejected!
    let rec = &restored.reconciliation;
    assert_eq!(rec.live_adopted_count(), 0);
    assert_eq!(rec.non_live_count(), 3);
    for pane_id in [p1, p2, p3] {
        assert_eq!(
            rec.panes
                .iter()
                .find(|e| e.pane_id == pane_id)
                .unwrap()
                .disposition,
            RestoredPaneDisposition::RefusedStaleRegistration {
                reason: StaleRegistrationReason::ModelOnlyPaneCannotAdoptLive
            }
        );
    }
    assert_eq!(
        rec.refused_orphan_candidates,
        vec![(9999, StaleRegistrationReason::UnknownAdoptionCandidate)]
    );

    // 7. REFUSE FALSE LIVE STATE ON THE REAL TARGET MUX:
    //    Without a real authenticated guardian lease, NO pane may falsely claim
    //    to be a live PTY: each restored pane is explicitly `is_model_only_inert()`,
    //    retained in layout via `ExitBehavior::Hold`, has no live foreground process,
    //    and fails every `writer().write()` with `BrokenPipe`, while orphan pane 9999
    //    was never added!
    assert!(target_mux.get_pane(9999).is_none());
    for (pane_id, expected_marker) in [
        (p1, "MODEL_ONLY_PANE_1"),
        (p2, "GUARDIAN_PANE_2"),
        (p3, "STALE_GUARDIAN_PANE_3"),
    ] {
        let pane = target_mux
            .get_pane(pane_id)
            .expect("restored pane must exist in target mux layout");
        assert!(
            pane.is_model_only_inert(),
            "non-live/unadopted pane {pane_id} must explicitly report is_model_only_inert() == true"
        );
        assert_eq!(
            pane.exit_behavior(),
            Some(config::ExitBehavior::Hold),
            "model-only inert pane {pane_id} must stay held in restored layout instead of auto-reaping"
        );
        assert!(
            pane.get_foreground_process_name(mux::pane::CachePolicy::FetchImmediate)
                .is_none(),
            "model-only inert pane {pane_id} must not report a live foreground child process"
        );
        let write_err = pane
            .writer()
            .write(b"probe")
            .expect_err("non-live restored pane must reject PTY writes fail-closed");
        assert_eq!(write_err.kind(), std::io::ErrorKind::BrokenPipe);
        assert!(
            pane_visible_text(&pane).contains(expected_marker),
            "restored inert pane {pane_id} must preserve terminal screen content '{expected_marker}'"
        );
    }

    // 8. PRESERVE WINDOW LAYOUT:
    assert_eq!(target_mux.iter_windows().len(), 2);
    assert_eq!(rec.preserved_windows.len(), 2);
    {
        let restored_win1 = target_mux.get_window(*win1).unwrap();
        assert_eq!(restored_win1.get_workspace(), "work");
        assert_eq!(restored_win1.len(), 2);
    }
    {
        let restored_win2 = target_mux.get_window(*win2).unwrap();
        assert_eq!(restored_win2.get_workspace(), "ops");
        assert_eq!(restored_win2.len(), 1);
    }

    // 9. PRESERVE PER-CLIENT FOCUS (AND FENCE STALE FOCUS):
    assert_eq!(
        target_mux
            .resolve_focused_pane(&client_a)
            .map(|(_, w, _, p)| (w, p)),
        Some((*win1, p2)),
        "client_a valid focus must be preserved"
    );
    assert_eq!(
        target_mux
            .resolve_focused_pane(&client_b)
            .map(|(_, w, _, p)| (w, p)),
        Some((*win1, p1)),
        "client_b valid model-only focus must be preserved"
    );
    assert_eq!(
        target_mux.resolve_focused_pane(&client_c),
        None,
        "client_c stale registration focus must be fenced, NEVER applied"
    );
    assert_eq!(target_mux.active_workspace_for_client(&client_c), "ops");
    assert!(matches!(
        rec.client_focus
            .iter()
            .find(|entry| matches!(entry, ReconciledClientFocus::FencedStaleFocus { client_id, .. } if client_id == &client_c_key)),
        Some(ReconciledClientFocus::FencedStaleFocus {
            reason: StaleRegistrationReason::RegistrationWireIdentityMismatch,
            ..
        })
    ));

    // 10. PRESERVE UNRESOLVED INPUT ENTRIES WITHOUT BLIND REPLAY:
    //     Retry unresolved serial=42 for client_a on target_mux -> MUST return
    //     Indeterminate (OutcomeUnknown) instead of executing or writing!
    let target_p2_reg = target_mux.capture_current_pane(p2).unwrap();
    let target_p1_reg = target_mux.capture_current_pane(p1).unwrap();
    let (sender_t, captured_t) = capturing_sender();
    let mut target_handler_a = SessionHandler::new_for_mux(sender_t, Arc::clone(&target_mux)).unwrap();
    target_handler_a.process_one(DecodedPdu {
        serial: 1,
        pdu: Pdu::SetClientId(SetClientId {
            client_id: (*client_a).clone(),
            is_proxy: false,
        }),
    });
    while executor.try_tick().unwrap() {}
    captured_t.lock().unwrap().clear();

    target_handler_a.process_one(DecodedPdu {
        serial: 2,
        pdu: Pdu::ReliablePaneWriteV1(ReliablePaneWriteV1 {
            pane_id: p2,
            pane_registration: Some(ReliablePaneRegistrationIdentityV1::from_bytes(
                target_p2_reg.wire_identity(),
            )),
            input_serial: InputSerial::from_millis_since_epoch(42),
            data: unresolved_payload.to_vec(),
        }),
    });
    while executor.try_tick().unwrap() {}
    let unresolved_retry_resp = captured_t.lock().unwrap().pop().unwrap();
    assert!(
        matches!(
            unresolved_retry_resp.pdu,
            Pdu::ReliablePaneWriteV1Response(ref resp)
                if resp.outcome == ReliablePaneWriteOutcomeV1::Indeterminate
        ),
        "preserved unresolved input must return Indeterminate (never blind replay), got {:?}",
        unresolved_retry_resp.pdu
    );

    // Retry durable prefix serial=41 for client_b on target_mux -> MUST return
    // DuplicateAppliedPrefix { bytes: 6 } without replaying!
    let (sender_tb, captured_tb) = capturing_sender();
    let mut target_handler_b =
        SessionHandler::new_for_mux(sender_tb, Arc::clone(&target_mux)).unwrap();
    target_handler_b.process_one(DecodedPdu {
        serial: 1,
        pdu: Pdu::SetClientId(SetClientId {
            client_id: (*client_b).clone(),
            is_proxy: false,
        }),
    });
    while executor.try_tick().unwrap() {}
    captured_tb.lock().unwrap().clear();
    target_handler_b.process_one(DecodedPdu {
        serial: 2,
        pdu: Pdu::ReliablePaneWriteV1(ReliablePaneWriteV1 {
            pane_id: p1,
            pane_registration: Some(ReliablePaneRegistrationIdentityV1::from_bytes(
                target_p1_reg.wire_identity(),
            )),
            input_serial: InputSerial::from_millis_since_epoch(41),
            data: durable_prefix_payload.to_vec(),
        }),
    });
    while executor.try_tick().unwrap() {}
    let prefix_retry_resp = captured_tb.lock().unwrap().pop().unwrap();
    assert!(
        matches!(
            prefix_retry_resp.pdu,
            Pdu::ReliablePaneWriteV1Response(ref resp)
                if resp.outcome == ReliablePaneWriteOutcomeV1::DuplicateAppliedPrefix { bytes: 6 }
        ),
        "preserved durable prefix must return DuplicateAppliedPrefix(6), got {:?}",
        prefix_retry_resp.pdu
    );

    // Also verify reconciliation when guardian is wholly unavailable (`guardian_available=false`):
    let offline_rec = reconcile_mixed_recovery(
        &mixed_image,
        &Uuid::from_bytes(target_incarnation.as_bytes()).to_string(),
        false,
        &[],
        &client_focus,
        &unresolved_inputs,
        &outstanding_renders,
    )
    .expect("guardian-unavailable mixed reconciliation must succeed honestly");
    assert_eq!(offline_rec.live_adopted_count(), 0);
    assert_eq!(
        offline_rec
            .panes
            .iter()
            .find(|e| e.pane_id == p1)
            .unwrap()
            .disposition,
        RestoredPaneDisposition::ModelOnlyInert
    );
    assert_eq!(
        offline_rec
            .panes
            .iter()
            .find(|e| e.pane_id == p2)
            .unwrap()
            .disposition,
        RestoredPaneDisposition::UnadoptedGuardianUnavailable
    );
    assert_eq!(offline_rec.preserved_unresolved_input_count(), 1);
    assert!(matches!(
        &offline_rec.input_obligations[0],
        ReconciledInputObligation::PreservedUnresolved {
            obligation,
            pane_input_fenced: true,
        } if !obligation.replay_permitted
    ));
    assert!(offline_rec.render_obligations[0].requires_authoritative_snapshot);

    // Emit and validate the portable trace fixture for mixed recovery!
    let mut trace = MuxDeliveryTraceRecorder::new(
        "e2e-mixed-recovery-reconciliation-v1",
        "Mixed model-only restore, partial live adoption, stale registration refusal, per-client focus, and preserved unresolved input",
        target_incarnation.as_bytes(),
        target_mux
            .topology_snapshot_authority()
            .unwrap()
            .1
            .get(),
    );
    trace
        .record(
            DeliveryAuthorityEnvelope {
                session_incarnation: hex::encode(target_incarnation.as_bytes()),
                topology_stream_id: None,
                topology_revision: target_mux.topology_snapshot_authority().unwrap().1.get(),
                pane_id: p3,
                pane_uuid: Some(p3_meta.pane_uuid.clone()),
                pane_registration: Some(hex::encode([0xde; 16])),
                ordered_offsets: DeliveryOrderedOffsets::default(),
                stage: DeliveryAckStage::KnownNotApplied,
            },
            MuxDeliveryTraceEventKind::StaleRegistrationRefused {
                reason: StaleRegistrationReason::RegistrationWireIdentityMismatch,
            },
            "refused_stale_registration_pane_3",
            None,
            Some("inert_model_only".into()),
            Some(0),
            Some(64),
            false,
            false,
            Some(true),
        )
        .unwrap();
    trace
        .record(
            DeliveryAuthorityEnvelope {
                session_incarnation: hex::encode(target_incarnation.as_bytes()),
                topology_stream_id: None,
                topology_revision: target_mux.topology_snapshot_authority().unwrap().1.get(),
                pane_id: p2,
                pane_uuid: Some(p2_meta.pane_uuid.clone()),
                pane_registration: Some(hex::encode(target_p2_reg.wire_identity())),
                ordered_offsets: DeliveryOrderedOffsets {
                    input_serial: Some(42),
                    input_bytes_requested: Some(unresolved_payload.len() as u32),
                    ..Default::default()
                },
                stage: DeliveryAckStage::Unresolved,
            },
            MuxDeliveryTraceEventKind::RecoveryReconciled,
            "unresolved_input_preserved_indeterminate_no_replay",
            Some(b""),
            Some("accepted_not_durable_quarantined".into()),
            Some(0),
            Some(64),
            false,
            false,
            Some(true),
        )
        .unwrap();
    let fixture = trace
        .finish(MuxDeliveryTraceInvariants {
            no_duplicate_input_bytes: true,
            no_blind_replay_of_unresolved: true,
            bounded_queue_respected: true,
            eventual_render_converged: true,
            no_false_live_state: true,
            preserved_unresolved_count: rec.preserved_unresolved_input_count(),
            live_adopted_panes: rec.live_adopted_count(),
            inert_or_refused_panes: rec.non_live_count(),
            ..Default::default()
        })
        .expect("mixed recovery trace fixture must validate");
    assert!(fixture.invariants.no_false_live_state);
    assert!(fixture.invariants.no_blind_replay_of_unresolved);

    drop(target_handler_a);
    drop(target_handler_b);
    for pane_id in [p1, p2, p3] {
        if let Some(pane) = target_mux.get_pane(pane_id) {
            pane.kill();
        }
        target_mux.remove_pane(pane_id);
    }
    for pane in [pane1, pane2, pane3] {
        let id = pane.pane_id();
        pane.kill();
        source_mux.remove_pane(id);
    }
    drop(win1);
    drop(win2);
    drop(target_mux);
    drop(source_mux);
    while executor.try_tick().unwrap() {}
}
