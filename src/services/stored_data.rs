//! What a player's TV has stored: `settings.json` and the four identity PEMs.
//!
//! The fixtures are the bytes the store writes. A change to the store, or to a type it
//! serializes, that moves one of these files fails here before it reaches a player.
//!
//! The folder is `$HOME`, installed once a process (`tv_store::install`), so each test runs in a
//! child process of this binary whose `$HOME` is a fresh temp folder. No test sets an environment
//! variable.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use pf_client_core::presets::{SettingsOverlay, StreamPreset};
use pf_client_core::profiles::ProfilePick;
use pf_client_core::settings::PadPrefs;
use pf_client_core::trust::{self, StatsVerbosity};

use crate::core::model::{AudioRoutePref, CodecPref, ExitAction, GamepadType, HdrDisplay, KnownHost};
use crate::core::settings::{default_document, ConsoleSettings, TvSettings};
use crate::core::VERSION;
use crate::services::paths::app_dir;
use crate::services::store::{load_or_create_identity, pq_identity_or_log as pq_identity, save, Persisted};
use crate::services::tv_store::load;

/// The document with no trailing newline, as the store writes it.
const SETTINGS: &str = include_str!("fixtures/settings.json");

/// The four identity files under the names the store gives them. The keys are made for
/// these tests and belong to no host.
const IDENTITY: [(&str, &[u8]); 4] = [
    (
        "client-cert.pem",
        include_bytes!("fixtures/test-identity-not-a-real-key/client-cert.pem"),
    ),
    (
        "client-key.pem",
        include_bytes!("fixtures/test-identity-not-a-real-key/client-key.pem"),
    ),
    (
        "client-mldsa87-cert.pem",
        include_bytes!("fixtures/test-identity-not-a-real-key/client-mldsa87-cert.pem"),
    ),
    (
        "client-mldsa87-key.pem",
        include_bytes!("fixtures/test-identity-not-a-real-key/client-mldsa87-key.pem"),
    ),
];

/// The version stamp of the release that wrote [`SETTINGS`].
const WRITTEN_BY: &str = "0.28.0";

const HOST_PIN: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90";
const HOST_PQ_PIN: &str = "0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";
const HOST_ID: &str = "0b1c2d3e-4f50-4a6b-8c7d-9e0f1a2b3c4d";
const PROFILE_ID: &str = "7a6b5c4d-3e2f-4a1b-9c8d-0e1f2a3b4c5d";
const PAD_KEY: &str = "054c:0ce6:DualSense Wireless Controller";
const PANEL: HdrDisplay = HdrDisplay {
    peak_nits: 1000,
    frame_avg_nits: 400,
    black_code: 72,
};

/// The document a TV that has paired a host, set every row off its default and made one
/// profile saves. Only fields a 0.28.0 build writes are set.
fn the_document() -> Persisted {
    let mut settings = default_document();
    settings.width = 3840;
    settings.height = 2160;
    settings.refresh_hz = 120;
    settings.bitrate_kbps = 80_000;
    settings.pyrowave_bpp = 1.25;
    settings.render_scale = 1.5;
    settings.video_fit = "crop".into();
    settings.screens = "all".into();
    settings.host_screen = "second".into();
    settings.set_gamepad_type(GamepadType::DualSense);
    settings.gamepad_forwarding = false;
    // A retired setting: a save keeps it without a field for it.
    settings
        .extra
        .insert(pf_client_core::settings::RETIRED_PIN.into(), PAD_KEY.into());
    settings.system_buttons = "forward".into();
    settings.guide_gesture = "off".into();
    settings.compositor = "hyprland".into();
    settings.touch_mode = "pointer".into();
    // Capture is off this TV's default; the flag below keeps the migration from undoing it.
    settings.mouse_mode = trust::MouseMode::Capture.as_name().into();
    settings.inhibit_shortcuts = false;
    settings.mic_enabled = true;
    settings.echo_cancel = false;
    settings.audio_channels = 6;
    settings.keep_host_audio = true;
    settings.set_codec_pref(CodecPref::Hevc);
    settings.decoder = "software".into();
    settings.adapter = "Test adapter".into();
    settings.enable_444 = true;
    settings.ten_bit_sdr = true;
    settings.present_priority = "smooth".into();
    settings.smooth_buffer = 3;
    settings.vsync = false;
    settings.allow_vrr = false;
    settings.set_stats_verbosity(StatsVerbosity::Detailed);
    settings.advanced_stats = true;
    settings.hud_placement = "bottomLeading".into();
    settings.stats_scale_pct = 125;
    settings.exit_hint = false;
    settings.keep_awake = false;
    settings.show_advanced = true;
    settings.fullscreen_on_stream = false;
    settings.ui_palette = "ocean".into();
    settings.follow_os_theme = false;
    settings.reduce_motion = true;
    settings.library_sort = "title".into();
    settings.library_view = "shelf".into();
    settings.library_sections = "desktops,-recent,games".into();
    settings.start_in = "library".into();
    settings.default_host = Some(HOST_ID.into());
    settings.auto_wake = false;
    settings.invert_scroll = true;
    settings.speaker_device = "alsa_output.test_sink".into();
    settings.pad_rumble = false;
    settings.pad_haptics = false;
    settings.pad_speaker = "off".into();
    settings.match_window = true;
    settings.last_window_w = 1920;
    settings.last_window_h = 1080;
    settings.pads.insert(
        PAD_KEY.into(),
        PadPrefs {
            speaker_volume: Some(60),
        },
    );
    settings.set_audio_route(AudioRoutePref::NdlOpus);
    settings.set_hdr_display(PANEL, true);
    settings.extra.insert("webos.game_picture".into(), false.into());
    // Another client's row: kept through a load and a save.
    settings.extra.insert("nx.handheld_gyro".into(), true.into());

    let host = KnownHost {
        shared: trust::KnownHost {
            name: "Living room PC".into(),
            addr: "192.168.1.40".into(),
            port: 47_989,
            fp_hex: HOST_PIN.into(),
            pq_pin: HOST_PQ_PIN.into(),
            pq_confirmed: true,
            paired: true,
            last_used: Some(1_780_000_000),
            mac: vec!["aa:bb:cc:dd:ee:ff".into()],
            os: "linux/arch".into(),
            mgmt_port: Some(47_991),
            clipboard_sync: true,
            keep_addr: true,
            preset_id: Some(PROFILE_ID.into()),
            pinned_presets: vec![PROFILE_ID.into()],
            game_presets: BTreeMap::from([("steam:1245620".into(), PROFILE_ID.into())]),
            id: Some(HOST_ID.into()),
            prev_addrs: vec!["192.168.1.38".into(), "100.64.0.7".into()],
            profile: Some(ProfilePick {
                id: "seat-kid".into(),
                display_name: "Kid".into(),
                avatar: Some("/api/v1/profiles/seat-kid/avatar".into()),
                remember: true,
            }),
            advert_name: "living-room-pc".into(),
            ..Default::default()
        },
        wol_auto: true,
        exit_action: ExitAction::Sleep,
    };
    let profile = StreamPreset {
        id: PROFILE_ID.into(),
        name: "Couch".into(),
        accent: Some("#7c3aed".into()),
        overrides: SettingsOverlay {
            bitrate_kbps: Some(40_000),
            codec: Some("h264".into()),
            hdr_enabled: Some(false),
            ..Default::default()
        },
        extra: BTreeMap::new(),
    };
    Persisted {
        settings,
        known_hosts: vec![host],
        selected_host: None,
        last_host_key: Some(HOST_PIN.into()),
        version: Some(WRITTEN_BY.into()),
        profiles: vec![profile],
        mouse_mode_migrated: true,
    }
}

/// Runs `body` with a fresh, empty `$HOME` and its path. `test` is this test's own name: the
/// parent re-runs the test binary on that one test with the folder set, and fails unless that
/// child ran and passed.
fn in_own_home(test: &str, body: impl FnOnce(&Path)) {
    const CHILD: &str = "PF_STORED_DATA_HOME";
    if let Some(home) = std::env::var_os(CHILD) {
        let home = PathBuf::from(home);
        crate::services::tv_store::install(crate::core::caps::VideoCaps::FULL);
        assert!(home.starts_with(std::env::temp_dir()), "{home:?} is not a temp folder");
        assert_eq!(app_dir(), home, "the store reads the temp folder");
        body(&home);
        return;
    }
    let home = std::env::temp_dir().join(format!("pf-webos-stored-data-{test}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let path = module_path!().split_once("::").unwrap().1;
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &format!("{path}::{test}"), "--nocapture"])
        .env("HOME", &home)
        .env(CHILD, &home)
        .output()
        .unwrap();
    let (out, err) = (
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(output.status.success() && out.contains("1 passed"), "{out}\n{err}");
    let _ = std::fs::remove_dir_all(&home);
}

fn document_file(home: &Path) -> PathBuf {
    home.join("settings.json")
}

/// The fixture as a build that stamps `version` leaves it: only that line differs.
fn stamped(version: &str) -> String {
    let line = format!("\"version\": \"{WRITTEN_BY}\"");
    assert_eq!(
        SETTINGS.matches(&line).count(),
        1,
        "the fixture carries one version stamp"
    );
    SETTINGS.replace(&line, &format!("\"version\": \"{version}\""))
}

#[test]
fn a_saved_document_keeps_its_bytes() {
    in_own_home("a_saved_document_keeps_its_bytes", |home| {
        save(&the_document()).unwrap();
        let written = std::fs::read_to_string(document_file(home)).unwrap();
        assert_eq!(written, SETTINGS);
    });
}

#[test]
fn a_stored_document_loads_with_every_field() {
    in_own_home("a_stored_document_loads_with_every_field", |home| {
        std::fs::write(document_file(home), SETTINGS).unwrap();
        let loaded = load();

        assert_eq!(loaded.last_host_key.as_deref(), Some(HOST_PIN));
        assert!(loaded.mouse_mode_migrated);
        assert_eq!(
            loaded.version.as_deref(),
            Some(VERSION),
            "a load stamps this build's version"
        );
        assert_eq!(loaded.profiles.len(), 1);
        let profile = &loaded.profiles[0];
        assert_eq!((profile.id.as_str(), profile.name.as_str()), (PROFILE_ID, "Couch"));
        assert_eq!(profile.accent.as_deref(), Some("#7c3aed"));
        assert_eq!(profile.overrides.bitrate_kbps, Some(40_000));
        assert_eq!(profile.overrides.codec.as_deref(), Some("h264"));
        assert_eq!(profile.overrides.hdr_enabled, Some(false));

        assert_eq!(loaded.known_hosts.len(), 1);
        let host = &loaded.known_hosts[0];
        assert_eq!(
            (host.name.as_str(), host.addr.as_str(), host.port),
            ("Living room PC", "192.168.1.40", 47_989)
        );
        assert_eq!((host.fp_hex.as_str(), host.paired), (HOST_PIN, true));
        assert_eq!((host.pq_pin.as_str(), host.pq_confirmed), (HOST_PQ_PIN, true));
        assert_eq!(host.prev_addrs, ["192.168.1.38", "100.64.0.7"]);
        assert_eq!(host.last_used, Some(1_780_000_000));
        assert_eq!(host.id.as_deref(), Some(HOST_ID));
        assert_eq!(host.mac, ["aa:bb:cc:dd:ee:ff"]);
        assert_eq!((host.os.as_str(), host.mgmt_port), ("linux/arch", Some(47_991)));
        assert!(host.clipboard_sync && host.keep_addr);
        assert_eq!(host.preset_id.as_deref(), Some(PROFILE_ID));
        assert_eq!(host.pinned_presets, [PROFILE_ID]);
        assert_eq!(host.game_presets["steam:1245620"], PROFILE_ID);
        assert_eq!(host.profile.as_ref().map(|p| p.display_name.as_str()), Some("Kid"));
        assert_eq!(host.advert_name, "living-room-pc");
        assert!(host.wol_auto);
        assert_eq!(host.exit_action, ExitAction::Sleep);

        let s = &loaded.settings;
        assert_eq!(
            (s.width, s.height, s.refresh_hz, s.bitrate_kbps),
            (3840, 2160, 120, 80_000)
        );
        assert_eq!(s.codec_pref(), CodecPref::Hevc);
        assert_eq!((s.present_priority.as_str(), s.smooth_buffer), ("smooth", 3));
        assert_eq!(s.hdr_display(), PANEL);
        assert!(s.hdr_calibrated());
        assert!(s.cursor_capture(), "a Capture saved after the migration stays");
        assert_eq!(s.gamepad_type(), GamepadType::DualSense);
        assert_eq!(s.audio_route(), AudioRoutePref::NdlOpus);
        assert!(!s.game_picture());
        assert_eq!(s.default_host.as_deref(), Some(HOST_ID));
        assert_eq!(s.pads[PAD_KEY].speaker_volume, Some(60));
        assert_eq!(s.extra["nx.handheld_gyro"], true, "another client's row is kept");

        let expected = Persisted {
            version: Some(VERSION.into()),
            ..the_document()
        };
        assert_eq!(loaded, expected);
    });
}

#[test]
fn a_loaded_document_saves_the_same_bytes() {
    in_own_home("a_loaded_document_saves_the_same_bytes", |home| {
        std::fs::write(document_file(home), SETTINGS).unwrap();
        let loaded = load();
        let expected = stamped(VERSION);
        assert_eq!(
            std::fs::read_to_string(document_file(home)).unwrap(),
            expected,
            "the load's own write changes the version stamp and nothing else"
        );
        save(&loaded).unwrap();
        assert_eq!(std::fs::read_to_string(document_file(home)).unwrap(), expected);
    });
}

#[test]
fn a_missing_document_loads_as_the_tv_defaults() {
    in_own_home("a_missing_document_loads_as_the_tv_defaults", |home| {
        assert!(!document_file(home).exists());
        let loaded = load();
        assert_eq!(loaded.settings, default_document());
        assert_eq!(loaded.settings.hdr_display(), HdrDisplay::DEFAULT);
        assert!(!loaded.settings.cursor_capture(), "a TV starts in Desktop mode");
        assert!(loaded.known_hosts.is_empty() && loaded.profiles.is_empty());
        assert_eq!(loaded.last_host_key, None);
        assert!(loaded.mouse_mode_migrated);
        assert_eq!(loaded.version.as_deref(), Some(VERSION));

        let kept: Persisted = serde_json::from_slice(&std::fs::read(document_file(home)).unwrap()).unwrap();
        assert_eq!(kept, loaded, "the first load writes the stamped defaults");
        assert!(!home.join("settings.json.bad").exists());
    });
}

#[test]
fn a_usable_identity_is_read_not_rewritten() {
    in_own_home("a_usable_identity_is_read_not_rewritten", |home| {
        for (name, bytes) in IDENTITY {
            std::fs::write(home.join(name), bytes).unwrap();
        }
        let (cert, key) = load_or_create_identity().unwrap();
        assert_eq!((cert.as_bytes(), key.as_bytes()), (IDENTITY[0].1, IDENTITY[1].1));
        let (cert, key) = pq_identity().expect("the ML-DSA-87 pair loads");
        assert_eq!((cert.as_bytes(), key.as_bytes()), (IDENTITY[2].1, IDENTITY[3].1));

        for (name, bytes) in IDENTITY {
            assert_eq!(
                std::fs::read(home.join(name)).unwrap(),
                bytes,
                "{name} is not rewritten"
            );
        }
        // The store's lock file beside each key is no stored data.
        let written = std::fs::read_dir(home).unwrap().map(|e| e.unwrap().file_name());
        assert_eq!(
            written
                .filter(|name| !name.to_string_lossy().ends_with(".lock"))
                .count(),
            IDENTITY.len(),
            "nothing is written beside the four files"
        );
    });
}
