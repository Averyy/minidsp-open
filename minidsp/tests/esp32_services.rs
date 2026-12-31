#[path = "../../app-esp32/src/bundle_update.rs"]
mod bundle;
#[path = "../../app-esp32/src/ezbeq_contract.rs"]
mod ezbeq_contract;
#[path = "../../app-esp32/src/service_input.rs"]
#[allow(dead_code)]
mod input;
#[path = "../../app-esp32/src/known_presets.rs"]
mod known_presets;
#[path = "../../app-esp32/src/operation.rs"]
mod operation;
#[path = "../../app-esp32/src/restores.rs"]
mod restores;
#[path = "../../app-esp32/src/resume.rs"]
mod resume;
#[cfg(unix)]
#[path = "../../app-esp32/src/tcp_bridge.rs"]
mod tcp_bridge;
#[path = "../../app-esp32/src/usb_schedule.rs"]
mod usb_schedule;

#[test]
fn audio_whose_frames_have_passed_goes_out_in_the_next_frame() {
    use usb_schedule::{Descriptor, LAST_PACKET, LIST_LEN, start_slot};
    let transfer = |first: usize| {
        let mut list = [Descriptor::default(); LIST_LEN];
        for packet in 0..3 {
            list[(first + packet) % LIST_LEN] = Descriptor {
                status: 1 << 31 | if packet == 2 { LAST_PACKET } else { 0 } | 192,
                buffer: packet as u32,
            };
        }
        list
    };
    for (first, next_frame) in [(63, 64 + 63), (13, 74), (11, 12), (11, 13)] {
        let mut list = transfer(first);
        assert_eq!(start_slot(&mut list, first, next_frame), first);
        assert_eq!(list, transfer(first), "{first} {next_frame}");
    }
    for late in 1..=40 {
        let (mut list, next_frame) = (transfer(62), 64 + late);
        assert_eq!(start_slot(&mut list, 62, next_frame), late % LIST_LEN);
        assert_eq!(list[late % LIST_LEN], transfer(62)[0]);
        assert_eq!(list[0].status, 0);
    }
}

#[test]
fn the_minidsp_goes_from_one_request_to_the_next() {
    use std::time::Duration;

    let lock = operation::OperationLock::default();
    let first = lock.try_begin();
    assert!(first.is_some() && lock.try_begin().is_none());
    assert!(lock.begin_within(Duration::from_millis(1)).is_none());
    std::thread::scope(|threads| {
        let waiting: Vec<_> = (0..4)
            .map(|_| threads.spawn(|| lock.begin_within(Duration::from_secs(3600)).is_some()))
            .collect();
        drop(first);
        assert!(waiting.into_iter().all(|thread| thread.join().unwrap()));
    });
    assert!(lock.try_begin().is_some());
}

#[test]
fn a_program_that_sends_a_fir_filter_gets_the_minidsp_next() {
    use minidsp_protocol::commands::{CMD_FIR_LOAD_DATA, CMD_FIR_LOAD_START};
    use std::time::Duration;

    let (long, sender, other) = (Duration::from_secs(3600), 1, 2);
    let lock = operation::OperationLock::default();
    let send_packet = |quiet_for| {
        let packet = lock.begin_for(sender, long).unwrap();
        packet.end_awaiting(Some(sender), quiet_for);
    };
    send_packet(long);
    assert!(lock.begin_within(long).is_none() && lock.begin_for(other, long).is_none());
    let is_misplaced = |payload: &[u8]| {
        let packet = lock.begin_for(sender, long).unwrap();
        packet.is_misplaced(sender, payload)
    };
    assert!(!is_misplaced(&[CMD_FIR_LOAD_DATA]));
    send_packet(Duration::ZERO);
    assert!(lock.begin_for(other, long).is_some());
    assert!(is_misplaced(&[CMD_FIR_LOAD_DATA]) && !is_misplaced(&[CMD_FIR_LOAD_START]));
    assert!(!is_misplaced(&[CMD_FIR_LOAD_DATA]));
    send_packet(long);
    drop(lock.begin_for(sender, long));
    assert!(lock.try_begin().is_some());
    send_packet(Duration::from_millis(20));
    assert!(lock.begin_after_programs(long).is_some());
    send_packet(long);
    lock.note_gone(other);
    assert!(lock.try_begin().is_none());
    lock.note_gone(sender);
    assert!(lock.try_begin().is_some());
    lock.try_begin().unwrap().end_awaiting(None, long);
    lock.note_gone(sender);
    assert!(lock.try_begin().is_none() && lock.begin_for(sender, long).is_none());
}

#[cfg(unix)]
#[test]
fn a_quiet_bridge_client_keeps_its_place() {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct StopAtTheEnd<'a>(&'a AtomicBool);
    impl Drop for StopAtTheEnd<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    fn ask(client: &mut TcpStream, requests: &[u8]) -> Vec<u8> {
        for &value in requests {
            client.write_all(&[2, value, value + 2]).unwrap();
        }
        let mut answers = vec![0; requests.len()];
        client.read_exact(&mut answers).unwrap();
        answers
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let stop = AtomicBool::new(false);
    let ended = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let stopped = || stop.load(Ordering::Relaxed);
            let answer = |sent: &mut Vec<u8>, request: &[u8]| {
                sent.push(request[0]);
                vec![request[0] + 1]
            };
            let ended = |sent: &Vec<u8>| ended.lock().unwrap().push(sent.clone());
            tcp_bridge::serve(&listener, stopped, |_| {}, answer, ended);
        });
        let _stop = StopAtTheEnd(&stop);
        let connect = || TcpStream::connect(address).unwrap();
        let mut clients: Vec<_> = (0..tcp_bridge::MAX_CLIENTS).map(|_| connect()).collect();
        for client in &mut clients {
            assert_eq!(ask(client, &[5]), [6]);
        }
        let many: Vec<u8> = (0..200).collect();
        assert_eq!(ask(&mut clients[1], &many)[199], 200);
        assert_eq!(ask(&mut clients[0], &[7]), [8]);

        assert!(matches!(connect().read(&mut [0]), Ok(0) | Err(_)));
        for client in &mut clients {
            assert_eq!(ask(client, &[1]), [2]);
        }
        clients.pop();
        assert_eq!(ask(&mut connect(), &[9]), [10]);
        assert_eq!(ended.lock().unwrap()[0], [5, 1]);
    });
    assert_eq!(
        ended.into_inner().unwrap().len(),
        tcp_bridge::MAX_CLIENTS + 1
    );
}

#[test]
fn a_run_that_was_cut_off_puts_back_only_what_nobody_changed_since() {
    use minidsp_protocol::eeprom::MasterStatusRaw;
    use restores::{Restore, VolumeRestore};
    const USB: u8 = 2;
    let restore = Restore {
        volume: Some(VolumeRestore {
            session_db: -60.0,
            previous_db: -10.0,
        }),
        source: Some(1),
        mute: None,
    };
    let now = |volume, source| {
        let status = MasterStatusRaw {
            volume,
            mute: 0,
            preset: 0,
            source,
        };
        let restore = restore.unless_changed_since(&status, Some(USB));
        (restore.volume.is_some(), restore.source.is_some())
    };
    assert_eq!(now(120, USB), (true, true));
    assert_eq!(now(90, USB), (false, true));
    assert_eq!(now(120, 0), (true, false));
}

#[test]
fn a_stored_preset_counts_while_its_token_does() {
    use known_presets::{KnownPreset, forget, load, mark_unknown, save};
    use minidsp_protocol::snapshot::RECOVERY_MODIFICATION_TOKEN as DEFAULT;
    let root = std::env::temp_dir().join(format!("esp-presets-test-{}", std::process::id()));
    let profile = minidsp_protocol::device::probe::identify(10, 100);
    let tokens = |first| [(0, first), (1, DEFAULT)].into();
    let default = load(&root, &profile, 7, &tokens([1; 4]))
        .remove(&1)
        .unwrap();
    assert!(default.complete && !default.contents.selector.is_empty());

    let mut changed = KnownPreset {
        token: [1; 4],
        ..default.clone()
    };
    changed.contents.scalar.insert(28, 0.1f32.to_bits());
    save(&root, 7, 0, &changed).unwrap();
    let known = |tokens| load(&root, &profile, 7, &tokens).remove(&0);
    assert_eq!(known(tokens([1; 4])), Some(changed.clone()));
    assert_eq!(known(tokens([2; 4])), None);
    assert_eq!(known(tokens(DEFAULT)), Some(default));
    assert_eq!(load(&root, &profile, 8, &tokens([1; 4])).get(&0), None);

    changed.unconfirmed_token = Some([2; 4]);
    save(&root, 7, 0, &changed).unwrap();
    for either in [[1; 4], [2; 4]] {
        assert_eq!(known(tokens(either)), Some(changed.clone()));
    }
    assert_eq!(known(tokens([3; 4])), None);

    changed.token = DEFAULT;
    save(&root, 7, 0, &changed).unwrap();
    assert_eq!(known(tokens(DEFAULT)), Some(changed));

    mark_unknown(&root, 7, &tokens(DEFAULT)).unwrap();
    let after = load(&root, &profile, 7, &tokens(DEFAULT));
    assert!(
        after
            .values()
            .all(|preset| !preset.complete && preset.contents.peq.is_empty())
    );
    forget(&root, 7, profile.presets).unwrap();
    let after = load(&root, &profile, 7, &tokens(DEFAULT));
    assert!(after.len() == 2 && after.values().all(|preset| preset.complete));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn loaded_films_are_remembered_for_each_minidsp() {
    use known_presets::{LoadedFilm, LoadedFilms, load_films, save_films};
    let root = std::env::temp_dir().join(format!("esp-films-test-{}", std::process::id()));
    let nothing = LoadedFilms::default();
    assert_eq!(load_films(&root, 7), nothing);
    let film = LoadedFilm {
        title: "Blade Runner 2049".into(),
        author: Some("mobe1969".into()),
        ..Default::default()
    };
    let films = [None, Some(film), None, None];
    save_films(&root, 7, &films).unwrap();
    assert_eq!(load_films(&root, 7), films);
    assert_eq!(load_films(&root, 8), nothing);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn ezbeq_patch_commands_apply_controls_before_entry_and_activate_last() {
    use ezbeq_contract::SlotStep::*;
    let patch = serde_json::json!({
        "id": "2", "entry": "digest", "active": true,
        "gains": [{"id": "1", "value": -8.0}],
        "mutes": [{"id": "2", "value": false}],
        "outputGains": [{"id": "1", "value": -3.0}],
        "outputMutes": [{"id": "1", "value": true}]
    });
    assert_eq!(
        ezbeq_contract::slot_steps(&patch).unwrap(),
        [Inputs, Outputs, Entry, Activate]
    );
    // An empty entry clears gains/mutes after the requested controls, as upstream does.
    let clear = serde_json::json!({"entry": "", "gains": [{"id": "1", "value": -8.0}]});
    assert_eq!(ezbeq_contract::slot_steps(&clear).unwrap(), [Inputs, Entry]);
}

#[test]
fn ezbeq_patch_active_false_also_activates_but_absent_active_does_not() {
    use ezbeq_contract::SlotStep::Activate;
    for active in [true, false] {
        assert_eq!(
            ezbeq_contract::slot_steps(&serde_json::json!({"id": "3", "active": active})).unwrap(),
            [Activate]
        );
    }
    assert!(
        ezbeq_contract::slot_steps(&serde_json::json!({"id": "3"}))
            .unwrap()
            .is_empty()
    );
    for active in [
        serde_json::Value::Null,
        serde_json::json!(1),
        serde_json::json!("false"),
    ] {
        assert!(ezbeq_contract::slot_steps(&serde_json::json!({"active": active})).is_err());
    }
}

#[test]
fn ezbeq_filters_use_the_inputs_and_then_the_chosen_outputs() {
    let bands = |hw_id, dsp_version, outputs: &[usize]| {
        let table = minidsp_protocol::device::probe::identify(hw_id, dsp_version).dsp_table;
        let table = table.unwrap();
        let used = ezbeq_contract::beq_bands(table, outputs);
        for (index, channels) in used.iter().enumerate() {
            let held = table.inputs[0].peq.len();
            let wanted: Vec<u16> = if index < held {
                table.inputs.iter().map(|ch| ch.peq[index].addr).collect()
            } else {
                let band = |&output: &usize| table.outputs[output].peq[index - held].addr;
                outputs.iter().map(band).collect()
            };
            assert_eq!(*channels, wanted, "({hw_id}, {dsp_version}) band {index}");
        }
        used.iter().map(Vec::len).collect::<Vec<_>>()
    };
    assert_eq!(bands(10, 100, &[2, 3]), [2; 10]);
    assert_eq!(bands(32, 115, &[]), [8; 10]);
    assert_eq!(bands(10, 101, &[2, 3]), [2; 10]);
    assert!(bands(10, 101, &[]).is_empty());
    assert_eq!(bands(1, 50, &[1]), [4, 4, 4, 4, 4, 1, 1, 1, 1, 1]);
    assert_eq!(bands(1, 51, &[1]), [10, 10, 10, 10, 10, 10, 1, 1, 1, 1]);
}

#[test]
fn ezbeq_empty_overwrite_bypasses_only_selected_channels_without_rewriting_coefficients() {
    use ezbeq_contract::BandAction;
    let biquads = ezbeq_contract::parse_biquads("\n  \n").unwrap();
    let mut inputs = [[false; 10]; 2];
    let mut outputs = [[false; 10]; 4];
    // The route passes only selected inputs/outputs to this same action planner.
    for bands in [&mut inputs[1], &mut outputs[2]] {
        let actions = ezbeq_contract::band_actions(&biquads, true, bands.len());
        assert_eq!(actions.len(), 10);
        for action in actions {
            match action {
                BandAction::Bypass { index } => bands[index] = true,
                BandAction::Write { .. } => panic!("empty uploads must not rewrite coefficients"),
            }
        }
    }
    assert_eq!(inputs, [[false; 10], [true; 10]]);
    assert_eq!(outputs, [[false; 10], [false; 10], [true; 10], [false; 10]]);
    assert!(ezbeq_contract::band_actions(&biquads, false, 10).is_empty());
    let coefficient = [1.0, 0.0, 0.0, 1.9, -0.95];
    assert_eq!(
        ezbeq_contract::band_actions(&[coefficient], false, 10),
        [BandAction::Write {
            index: 0,
            coefficients: coefficient
        }]
    );
}

fn pending(name: &str, old: u64, new: u64) -> bundle::PendingFile<'_> {
    bundle::PendingFile {
        name,
        old_size: old * 4096,
        new_size: new * 4096,
    }
}

#[test]
fn bundle_plan_publishes_data_files_only_after_all_of_them_downloaded() {
    use bundle::Step::{Download, Publish};
    let files = [
        pending("catalogue.bin", 2, 2),
        pending("ui/index.html", 1, 1),
        pending("entry-metadata.jsonl", 2, 2),
    ];
    assert_eq!(
        bundle::replacement_plan(&files, 5 * 4096, 4096).unwrap(),
        [
            Download(0),
            Download(2),
            Publish(0),
            Publish(2),
            Download(1),
            Publish(1)
        ]
    );
}

#[test]
fn bundle_plan_gives_up_the_proxied_listing_to_keep_the_index_consistent() {
    use bundle::Step::{Delete, Download, Publish};
    let files = [
        pending("entry-metadata.jsonl", 3, 3),
        pending("database.json.gz", 4, 4),
        pending("catalogue.bin", 4, 4),
    ];
    assert_eq!(
        bundle::replacement_plan(&files, 5 * 4096, 4096).unwrap(),
        [
            Delete(1),
            Download(2),
            Download(0),
            Publish(2),
            Publish(0),
            Download(1),
            Publish(1)
        ]
    );
}

#[test]
fn bundle_plan_falls_back_to_one_at_a_time_then_delete_first_within_the_margin() {
    use bundle::Step::{Delete, Download, Publish};
    let files = [
        pending("ui/assets/a.js", 2, 2),
        pending("ui/assets/b.js", 2, 2),
    ];
    assert_eq!(
        bundle::replacement_plan(&files, 3 * 4096, 4096).unwrap(),
        [Download(0), Publish(0), Download(1), Publish(1)]
    );
    assert_eq!(
        bundle::replacement_plan(&files, 3 * 4096 - 1, 4096).unwrap(),
        [
            Delete(0),
            Download(0),
            Publish(0),
            Delete(1),
            Download(1),
            Publish(1)
        ]
    );
    let added = [bundle::PendingFile {
        name: "new",
        old_size: 0,
        new_size: 1,
    }];
    assert!(bundle::replacement_plan(&added, 8191, 4096).is_err());
    assert!(bundle::replacement_plan(&added, 8192, 4096).is_ok());
    let overflow = [bundle::PendingFile {
        name: "new",
        old_size: 0,
        new_size: u64::MAX,
    }];
    assert!(bundle::replacement_plan(&overflow, u64::MAX, 4096).is_err());
}

#[test]
fn bundle_plan_publishes_ui_index_last_and_accounts_for_its_peak() {
    use bundle::Step::Publish;
    let files = [
        pending("ui/index.html", 10, 1),
        pending("ui/static/main.js", 1, 1),
    ];
    for available in [4096, 3 * 4096] {
        let plan = bundle::replacement_plan(&files, available, 4096).unwrap();
        assert_eq!(plan.last(), Some(&Publish(0)));
    }
    // The index's large shrink cannot fund assets before it publishes.
    let files = [
        pending("ui/index.html", 10, 1),
        pending("ui/static/main.js", 0, 1),
    ];
    assert!(bundle::replacement_plan(&files, 4096, 4096).is_err());
}

#[test]
fn captive_dns_answers_an_edns_query_with_matching_record_counts() {
    // "a.com" A IN with an OPT record in the additional section.
    let mut query = vec![0x12, 0x34, 1, 0, 0, 1, 0, 0, 0, 0, 0, 1];
    query.extend_from_slice(b"\x01a\x03com\x00\x00\x01\x00\x01");
    let question_end = query.len();
    query.extend_from_slice(&[0, 0, 41, 0x10, 0, 0, 0, 0, 0, 0, 0]);
    let reply = input::captive_dns_reply(&query, [192, 168, 100, 1]).unwrap();
    assert_eq!(reply[4..12], [0, 1, 0, 1, 0, 0, 0, 0]);
    assert_eq!(reply[12..question_end], query[12..question_end]);
    assert_eq!(reply.len(), question_end + 16);
    assert!(reply.ends_with(&[192, 168, 100, 1]));
}

#[test]
fn provisioning_rejects_credentials_the_radio_cannot_store() {
    assert!(input::wifi_credentials_error(&"s".repeat(32), &"p".repeat(64)).is_none());
    assert!(input::wifi_credentials_error("open-network", "").is_none());
    for (ssid, password) in [
        ("", "password1"),
        (&*"s".repeat(33), "password1"),
        ("home", "short"),
        ("home", &*"p".repeat(65)),
    ] {
        assert!(input::wifi_credentials_error(ssid, password).is_some());
    }
}

#[test]
fn setup_page_escapes_broadcast_network_names() {
    let template = r#"<!-- <input value="Example"> --><div id="nets">{{networks}}</div>"#;
    let network = |name: &str, rssi| input::Network {
        name: name.into(),
        secured: true,
        rssi,
    };
    let found = input::network_list(vec![
        network("\"><script>x()</script>", -80),
        network("Home", -75),
        network("Home", -50),
        network("", -40),
    ]);
    let page = input::setup_page(template, &found, None, false);
    assert!(!page.contains("<script>") && !page.contains("Example"));
    assert!(page.contains("value=\"&quot;&gt;&lt;script&gt;x()&lt;/script&gt;\""));
    assert_eq!(page.matches("value=\"Home\"").count(), 1);
    assert!(page.find("value=\"Home\"") < page.find("value=\"&quot;"));
}

#[test]
fn setup_page_names_the_network_that_the_board_could_not_join() {
    let found = ["Home", "Guest"].map(|name| input::Network {
        name: name.into(),
        secured: true,
        rssi: -50,
    });
    let not_joined = ("Home".to_string(), input::NotJoined::Refused);
    let page = input::setup_page(
        r#"<p id="choose"></p>{{networks}}"#,
        &found,
        Some(&not_joined),
        false,
    );
    assert!(page.contains("Couldn’t join “Home”. Check the password"));
    assert!(page.contains(r#"value="Home" required checked>"#));
    assert!(page.contains(r#"value="Guest" required>"#));
}

#[test]
fn a_long_write_starts_over_once_when_the_device_comes_back() {
    let failed = |device, error, started_over| {
        Err(resume::Stopped::Failed {
            device,
            error,
            started_over,
        })
    };
    // Each device is the number of writes it takes before it stops answering.
    let write = |first: usize, second: Option<usize>| {
        let mut written = Vec::new();
        let result = resume::run(
            first,
            |&device| {
                written.push(device.min(4));
                Some(if device >= 4 { Ok("done") } else { Err(device) })
            },
            |&device, _| device != 3,
            |_, _| second,
        );
        (result, written)
    };
    assert_eq!(write(2, Some(9)), (Ok((9, "done")), vec![2, 4]));
    assert_eq!(write(2, Some(1)), (failed(Some(1), 1, true), vec![2, 1]));
    assert_eq!(write(2, None), (failed(None, 2, false), vec![2]));
    let refused_by_a_device_that_still_answers = write(3, Some(9));
    assert_eq!(
        refused_by_a_device_that_still_answers,
        (failed(Some(3), 3, false), vec![3])
    );
}

#[test]
fn a_refusal_counts_as_a_failure_once_the_first_try_may_have_written() {
    let refused_on_try = |refused: usize| {
        let mut tries = 0;
        let stopped = resume::run(
            (),
            |_| {
                tries += 1;
                Some(Err::<(), u16>(if tries == refused { 409 } else { 504 }))
            },
            |_, &status| status == 504,
            |_, _| Some(()),
        );
        stopped.unwrap_err().status(|&status| status)
    };
    assert_eq!(refused_on_try(1), 409);
    assert_eq!(refused_on_try(2), 500);
}
