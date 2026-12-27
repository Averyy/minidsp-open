#[path = "../../app-esp32/src/bundle_update.rs"]
mod bundle;
#[path = "../../app-esp32/src/ezbeq_contract.rs"]
mod ezbeq_contract;
#[path = "../../app-esp32/src/service_input.rs"]
#[allow(dead_code)]
mod input;
#[path = "../../app-esp32/src/resume.rs"]
mod resume;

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
    let page = input::setup_page(template, &found, false);
    assert!(!page.contains("<script>") && !page.contains("Example"));
    assert!(page.contains("value=\"&quot;&gt;&lt;script&gt;x()&lt;/script&gt;\""));
    assert_eq!(page.matches("value=\"Home\"").count(), 1);
    assert!(page.find("value=\"Home\"") < page.find("value=\"&quot;"));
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
