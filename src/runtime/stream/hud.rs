//! What is over the video: the stats panel, a notice, the exit hint and the dial, which
//! [`StreamUi`] draws, and this client's log tail under them. All on one transparent pass over
//! NDL's punch-through plane.
//!
//! The window is never shown/hidden (that crashed an earlier attempt, see docs/NOTES.md), so
//! these draw onto the transparent stream window via per-pixel alpha, and the last one leaving
//! has to wipe what it left behind.

use super::*;
use pf_console_ui::Painted;
use punktfunk_core::hud::{self as core_hud, Extra, History, HudCorner, HudLine, Role, StatsSnapshot, StatsVerbosity};
use punktfunk_core::quic::v2::hello::{RoleEcho, ScreenEcho, ScreenWish};
use punktfunk_core::quic::LaunchOutcome;
use skia_safe::utils::new_null_canvas;

/// Time between two passes. The loop runs every 2 ms; nothing over the video needs more than 60 Hz.
const PASS_EVERY: Duration = Duration::from_millis(16);
/// The log tail is read again this often: reading it takes the lock every log write takes.
const LOG_EVERY: Duration = Duration::from_millis(500);
/// How long the core counts for one set of the stats panel's figures. Every rate is per window.
const WINDOW: Duration = Duration::from_secs(1);
/// How long a notice stands before it fades.
const NOTICE_FOR: Duration = Duration::from_secs(2);
/// The same for the one that asks the player to change a setting, and is said only once.
const BEHIND_FOR: Duration = Duration::from_secs(12);
/// How long a freeze-until-reanchor hold must last before the notice names it. An RFI recovery
/// lifts a hold within a round trip and the startup capacity probe's own loss clears at the
/// burst's end; a notice for those flashed on every blip and said nothing the picture did not.
const HOLD_TOAST_AFTER: Duration = Duration::from_millis(300);

/// What this client says of its stream, across ticks.
pub(super) struct Hud {
    stats: Stats,
    /// Top right until the player picks a corner; the size multiplies the display's.
    corner: HudCorner,
    scale: f32,
    /// CPU ticks at the last snapshot, for the panel's CPU line.
    prev_cpu: Option<(u64, Instant)>,
    /// What just happened, and until when it is said.
    notice: Option<(String, Instant)>,
    /// When the current freeze-until-reanchor hold began (`stats.holding`, see `session::pump`),
    /// and whether it has been announced — see [`HOLD_TOAST_AFTER`].
    hold_since: Option<Instant>,
    hold_toasted: bool,
    /// The host's last launch verdict the notice read ([`launch_line`]).
    launch_told: Option<LaunchOutcome>,
    /// [`Hud::note_behind`] has spoken.
    behind_told: bool,
    /// The canvas does not hold the last pass: the dialog had it, a frame could not draw, or the
    /// log tail came or went. The next pass draws, whatever changed.
    owed: bool,
    passed_at: Option<Instant>,
    logged_at: Option<Instant>,
    /// One line per streak of undrawable frames — see `overlay::drawn`.
    warned: bool,
    log_rows: overlay::LogRows,
}

impl Hud {
    /// What a stream starts with, the screen's start line ([`screen_line`]) among it.
    /// `initial_wipe` is the stream's first clear, which stays owed when it could not draw.
    pub(super) fn new(settings: &store::Settings, connected: &session::Connected, initial_wipe: Result<()>) -> Self {
        // The session starts where the setting says; the dial flips it from there.
        connected.client.set_invert_scroll(settings.invert_scroll);
        let mut warned = false;
        let owed = !overlay::drawn(initial_wipe, &mut warned);
        let shared = connected.client.screen() == Some(&ScreenEcho::Shared);
        let wish = ScreenWish::parse(&settings.host_screen);
        let start = screen_line(shared, wish.as_ref(), connected.client.role());
        let hud = Self {
            stats: Stats::new(settings.stats_verbosity(), settings.advanced_stats),
            corner: settings.hud_corner(HudCorner::TopRight),
            scale: core_hud::stats_scale(settings.stats_scale_pct),
            prev_cpu: None,
            notice: start.map(|line| (line, Instant::now() + NOTICE_FOR)),
            hold_since: None,
            hold_toasted: false,
            launch_told: None,
            behind_told: false,
            owed,
            passed_at: None,
            logged_at: None,
            warned,
            log_rows: overlay::LogRows::default(),
        };
        hud.count(connected);
        hud
    }

    pub(super) fn tier(&self) -> StatsVerbosity {
        self.stats.tier
    }

    /// The pumps skip every counter that only the stats panel reads while it is off.
    fn count(&self, connected: &session::Connected) {
        connected.stats().set_diagnostics(self.stats.on());
        connected.set_hud_enabled(self.stats.on());
    }

    /// The next stats tier (green, or the dial).
    pub(super) fn cycle_stats(&mut self, connected: &session::Connected) {
        self.stats.cycle();
        self.count(connected);
    }

    /// Draw on the next pass, whatever changed.
    pub(super) fn redraw_now(&mut self) {
        self.owed = true;
    }

    /// Connection-issue notice, once per hold that outlasts [`HOLD_TOAST_AFTER`] — the same
    /// "network trouble" signal the stats panel's "Beat" line reads, visible without the
    /// panel open. No matching "recovered" notice: the picture resuming is that signal.
    pub(super) fn note_hold(&mut self, holding: bool) {
        if holding {
            let since = *self.hold_since.get_or_insert_with(Instant::now);
            if !self.hold_toasted && since.elapsed() >= HOLD_TOAST_AFTER {
                self.hold_toasted = true;
                tracing::warn!("connection issues detected (freeze-until-reanchor)");
                self.say(pf_l10n::console::console_notice_recovering().into());
            }
        } else {
            self.hold_since = None;
            self.hold_toasted = false;
        }
    }

    /// The host's line for a launch it refused or could not start, once per verdict. A game the
    /// player got says nothing.
    pub(super) fn note_launch(&mut self, now: Option<LaunchOutcome>) {
        if let Some(line) = launch_line(&mut self.launch_told, now) {
            tracing::info!("stream: launch notice: {line}");
            self.say(line);
        }
    }

    /// The decoder fell behind the stream (`ndl::v2::backlog`): what to lower, once per stream.
    pub(super) fn note_behind(&mut self, client: &punktfunk_core::client::NativeClient) {
        if std::mem::replace(&mut self.behind_told, true) {
            return;
        }
        let mode = client.mode();
        let line = pf_l10n::client::notice_falling_behind(mode.width, mode.height);
        self.say_for(line, BEHIND_FOR);
    }

    /// One notice at a time, each up for [`NOTICE_FOR`].
    fn say(&mut self, line: String) {
        self.say_for(line, NOTICE_FOR);
    }

    fn say_for(&mut self, line: String, time: Duration) {
        self.notice = Some((line, Instant::now() + time));
    }

    /// Whether a frame drew — see `overlay::drawn`.
    pub(super) fn drawn(&mut self, result: Result<()>) -> bool {
        overlay::drawn(result, &mut self.warned)
    }

    /// One pass over the video. It draws where `over` or the log tail asks for it, both in one
    /// frame, since every frame starts from a cleared canvas. While the stop dialog has a frame of
    /// its own on screen (`dialog_shown`) time passes for `over` unseen: a notice that ends under
    /// the dialog must not fade out after it.
    pub(super) fn draw(&mut self, cx: &mut Cx<'_>, over: &mut StreamUi, ring: &RingFacts, dialog_shown: bool) {
        self.owed |= dialog_shown;
        let now = Instant::now();
        // `StreamUi` moves by the time between two `set`s, so an unpaced `set` whose frame is left
        // out would lose that time.
        if self.passed_at.is_some_and(|at| now.duration_since(at) < PASS_EVERY) {
            return;
        }
        self.passed_at = Some(now);
        if self.stats.due(now) {
            let mut snap = cx.connected.hud_snapshot();
            // The core's own lines come first: the link's, and its warning at the quality floor.
            snap.extras.extend(tv_extras(cx.connected, &mut self.prev_cpu));
            // The snapshot closes the window, which puts it in the history.
            self.stats.take(snap, cx.connected.client.hud().history(), now);
        }
        self.notice = self.notice.take().filter(|(_, until)| now < *until);
        let exit = (cx.settings.exit_hint && over.says_exit()).then(|| exit_hint_text(cx.pads));
        let facts = StreamFacts {
            stats: self.stats.panel.as_ref(),
            stats_corner: self.corner,
            stats_scale: self.scale,
            exit: exit.as_deref(),
            notice: self.notice.as_ref().map(|(line, _)| line.as_str()),
            ring: Some(ring),
            ..overlay::facts(cx.display, now)
        };
        let moved = over.set(&facts, None, &cx.ui, cx.fonts);
        if dialog_shown {
            if moved {
                over.frame(&new_null_canvas(), None, &cx.ui, cx.fonts);
                cx.ui = overlay::next_look(&cx.ui, cx.settings);
            }
            return;
        }
        let log_due = log_overlay_state() != LogOverlayState::Off
            && self.logged_at.is_none_or(|at| now.duration_since(at) >= LOG_EVERY);
        if !(moved || log_due || self.owed) {
            return;
        }
        let log_lines = log_overlay_lines();
        self.logged_at = Some(now);
        let log_rows = &mut self.log_rows;
        let mut blank = false;
        let frame = overlay::frame(
            cx.gl,
            cx.window,
            cx.fonts,
            &cx.ui,
            cx.display,
            overlay::TRANSPARENT,
            |f| {
                blank = log_lines.is_none();
                if let Some(lines) = log_lines {
                    overlay::log(f, log_rows, lines);
                }
                blank &= is_blank(over.frame(f.canvas, None, f.ui, f.fonts));
            },
        );
        cx.ui = overlay::next_look(&cx.ui, cx.settings);
        // Nothing else clears this window once the last of it has faded out. A frame that could not
        // draw stays owed.
        self.owed = !(self.drawn(frame) && (!blank || self.drawn(overlay::wipe(cx.gl, cx.window, cx.fonts))));
    }
}

/// The stats panel: its tier, and the last window of figures laid out at it.
struct Stats {
    /// Green cycles it, session-only.
    tier: StatsVerbosity,
    advanced: bool,
    /// The last window and the minute up to it.
    last: Option<(StatsSnapshot, History)>,
    /// `last` at `tier`. `None` while that is off.
    panel: Option<core_hud::Panel>,
    /// When the window that is open now began. `None`: at the start of the stream.
    opened: Option<Instant>,
}

impl Stats {
    fn new(tier: StatsVerbosity, advanced: bool) -> Self {
        Self {
            tier,
            advanced,
            last: None,
            panel: None,
            opened: None,
        }
    }

    fn on(&self) -> bool {
        self.tier != StatsVerbosity::Off
    }

    /// Steps to the next tier, which shows the last window. A new one now would last less than a
    /// second and stand in the charts as if it had. Nothing counts while the panel is off, so one
    /// that is turned on opens its window here.
    fn cycle(&mut self) {
        if !self.on() {
            self.opened = Some(Instant::now());
        }
        self.tier = self.tier.next();
        self.lay();
    }

    /// Whether the window that is open has lasted [`WINDOW`] at `now`.
    fn due(&self, now: Instant) -> bool {
        self.on() && self.opened.is_none_or(|at| now.duration_since(at) >= WINDOW)
    }

    /// Takes the window that closed at `now` and the minute up to it.
    fn take(&mut self, snap: StatsSnapshot, minute: History, now: Instant) {
        self.opened = Some(now);
        self.last = Some((snap, minute));
        self.lay();
    }

    /// Lays the last window out at the tier. What the green button does next is the last line of
    /// the foot. The capsule at Compact has no foot for it.
    fn lay(&mut self) {
        let last = self.last.as_ref();
        self.panel = last.and_then(|(snap, minute)| core_hud::panel(snap, minute, self.tier, self.advanced));
        if let Some(core_hud::Panel::Grid(grid)) = &mut self.panel {
            grid.foot.push(HudLine::new(Role::Muted, stats_hint(self.tier)));
        }
    }
}

/// Whether a frame of `StreamUi` drew nothing. A part that fades out still draws.
fn is_blank(painted: Painted<'_>) -> bool {
    matches!(painted, Painted::Rects([]))
}

/// The line a launch verdict owes the player, once per verdict: `told` is the last one read.
/// `None` for a verdict already told, and for a game the player got.
fn launch_line(told: &mut Option<LaunchOutcome>, now: Option<LaunchOutcome>) -> Option<String> {
    if now.is_none() || now == *told {
        return None;
    }
    *told = now;
    told.as_ref().and_then(pf_client_core::host_text::launch_notice)
}

/// The one line a stream owes about its screen at start: that it is another device's, else why
/// it is not the one the preset asked for. One toast slot; a shared screen explains a lost wish.
fn screen_line(shared: bool, wish: Option<&ScreenWish>, echo: Option<RoleEcho>) -> Option<String> {
    if shared {
        return Some(pf_l10n::client::notice_shared_screen().into());
    }
    pf_client_core::host_text::screen_wish_line(wish, echo?.reason)
}

/// How to leave with the input in hand: the pad's End stream shortcut when a controller is
/// attached and has one, else the remote's held Back.
fn exit_hint_text(pads: &pads::Pads) -> String {
    use pf_client_core::shortcuts::{Action, Client, Device};
    let end = Action::Slot(pf_client_core::overlay_actions::SlotId::EndStream);
    let trigger = (pads.shortcuts().bindings.iter())
        .find(|b| b.action == end && b.trigger.device() == Device::Pad)
        .filter(|_| !pads.is_empty())
        .map(|b| &b.trigger);
    match trigger {
        Some(t) if !t.hold() => pf_l10n::client::notice_exit_keys(t.chord(Client::WebOS)),
        Some(t) => pf_l10n::client::notice_exit_hold(t.chord(Client::WebOS)),
        None => pf_l10n::client::notice_exit_hold("Back"),
    }
}

/// What the green button does next: more detail, or hide from the top tier.
fn stats_hint(tier: StatsVerbosity) -> String {
    // The remote's colour key is its name on the TV, not a word to translate.
    match tier {
        StatsVerbosity::Detailed | StatsVerbosity::Off => pf_l10n::console::console_webos_stats_hide("green"),
        StatsVerbosity::Compact | StatsVerbosity::Normal => pf_l10n::console::console_webos_stats_more("green"),
    }
}

/// Lines only this client measures: NDL's feed, backlog and hold, the audio route, the pacing
/// loop, and this process's CPU and memory. `prev_cpu` spans CPU ticks between two calls.
fn tv_extras(connected: &session::Connected, prev_cpu: &mut Option<(u64, Instant)>) -> Vec<Extra> {
    let stats = connected.stats();
    let backlog = stats.render_backlog.load(Ordering::Relaxed);
    let mut ndl = pf_l10n::console::console_webos_overlay_ndl(
        format!("{:.1}", stats.feed_us.load(Ordering::Relaxed) as f32 / 1000.0),
        if backlog < 0 {
            pf_l10n::console::console_webos_overlay_na().to_string()
        } else {
            backlog.to_string()
        },
    );
    if stats.holding.load(Ordering::Relaxed) {
        ndl.push_str(" · ");
        ndl.push_str(pf_l10n::console::console_webos_overlay_holding());
    }
    // NDL paces the picture on the plane's lead, so a lead sagging towards zero reads as stutter.
    let layout = connected.audio_layout();
    let audio = if connected.audio_route.on_ndl_plane() {
        pf_l10n::console::console_webos_overlay_audio_ndl(
            connected.audio_route.overlay_tag(),
            layout,
            stats.audio_plane_lead_ms.load(Ordering::Relaxed),
            format!("{:+}", stats.av_offset_ms.load(Ordering::Relaxed)),
        )
    } else {
        pf_l10n::console::console_webos_overlay_audio_buf(
            connected.audio_route.overlay_tag(),
            layout,
            connected.audio_buffer_ms(),
        )
    };
    // `cushion` leads: it is the only figure here that answers "is the presentation setting doing
    // anything". Jitter is the measured residual, independent of the cushion by construction, and
    // `late` is cumulative — neither moves when the setting does.
    let slack = stats.pacing_min_slack_us.load(Ordering::Relaxed);
    let mut pacing = pf_l10n::console::console_webos_overlay_pacing(
        format!("{:.1}", stats.pacing_cushion_us.load(Ordering::Relaxed) as f32 / 1000.0),
        format!("{:.1}", stats.pacing_jitter_us.load(Ordering::Relaxed) as f32 / 1000.0),
        stats.pacing_late.load(Ordering::Relaxed),
    );
    // Worst complete-AU margin of the last window. Negative while jitter reads healthy is a
    // large frame finishing against the deadline its first piece set.
    if slack != i32::MIN {
        pacing.push_str(" · ");
        pacing.push_str(&pf_l10n::console::console_webos_overlay_slack(format!(
            "{:+.1}",
            slack as f32 / 1000.0
        )));
    }
    let mut out = vec![Extra::detail(ndl), Extra::detail(audio), Extra::detail(pacing)];
    // The set's own headroom, in both vocabularies. CPU shows from the second sample on.
    if let Some((ticks, mem_bytes)) = crate::platform::webos::device::process_cpu_mem() {
        let cpu = prev_cpu.map(|(prev, at)| {
            let secs = at.elapsed().as_secs_f64().max(0.001);
            let pct =
                ticks.saturating_sub(prev) as f64 / crate::platform::webos::device::clock_ticks_per_sec() as f64 / secs
                    * 100.0;
            pf_l10n::console::console_webos_overlay_cpu(format!("{pct:.0}"))
        });
        *prev_cpu = Some((ticks, Instant::now()));
        let ram = pf_l10n::console::console_webos_overlay_ram(format!("{:.0}", mem_bytes as f64 / (1024.0 * 1024.0)));
        out.push(Extra {
            text: match cpu {
                Some(cpu) => format!("{cpu} · {ram}"),
                None => ram,
            },
            tier: StatsVerbosity::Detailed,
            advanced_only: false,
            role: Role::Muted,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use pf_console_ui::theme;
    use punktfunk_core::quic::v2::hello::RoleReason;

    /// Passes over a stream whose only notice is said at the start, for four seconds, the ones for
    /// which `under` holds unseen. Answers each frame on the canvas: its time, and whether it was
    /// blank.
    fn notice_frames(under: impl Fn(Duration) -> bool) -> Vec<(Duration, bool)> {
        let (fonts, look) = (theme::build_fonts().unwrap(), theme::Frame::default());
        let mut target = skia_safe::surfaces::raster_n32_premul((1280, 720)).unwrap();
        let (mut over, start, mut owed) = (StreamUi::default(), Instant::now(), false);
        let mut frames = Vec::new();
        for pass in 0..250 {
            let at = PASS_EVERY * pass;
            let now = start + at;
            let facts = StreamFacts {
                notice: (now < start + NOTICE_FOR).then_some("Reconnecting"),
                ..overlay::facts((1280, 720), now)
            };
            let moved = over.set(&facts, None, &look, &fonts);
            owed |= under(at);
            if under(at) {
                if moved {
                    over.frame(&new_null_canvas(), None, &look, &fonts);
                }
            } else if moved || std::mem::take(&mut owed) {
                owed = false;
                frames.push((at, is_blank(over.frame(target.canvas(), None, &look, &fonts))));
            }
        }
        frames
    }

    /// A notice this client ends is drawn on through its fade, and only then comes the one blank
    /// frame that has the window wiped.
    #[test]
    fn the_wipe_waits_for_a_notice_to_fade_out() {
        let frames = notice_frames(|_| false);
        let ((gone, blank), drawn) = frames.split_last().unwrap();
        assert!(*blank && drawn.iter().all(|(_, blank)| !blank));
        assert!(drawn.iter().filter(|(at, _)| *at >= NOTICE_FOR).count() > 10);
        let fade = *gone - NOTICE_FOR;
        assert!(fade < Duration::from_secs(1), "{fade:?}");
    }

    /// What ended under the stop dialog does not come back to fade out after it.
    #[test]
    fn a_notice_that_ends_under_the_dialog_stays_gone() {
        let dialog = |at: Duration| at >= Duration::from_secs(1) && at < Duration::from_secs(3);
        let frames = notice_frames(dialog);
        let after: Vec<bool> = frames
            .iter()
            .filter(|(at, _)| *at >= Duration::from_secs(3))
            .map(|(_, blank)| *blank)
            .collect();
        assert_eq!(after, [true]);
    }

    /// Up a tier or turned on again, the panel shows the window it had, and the next one is due a
    /// whole second later. Green's own line is the last of the foot, once.
    #[test]
    fn green_shows_the_same_window_at_the_next_tier() {
        let snap = StatsSnapshot {
            window_ms: 1000,
            received: 118,
            ..StatsSnapshot::default()
        };
        let mut minute = History::default();
        minute.push(core_hud::Sample::default());
        let mut stats = Stats::new(StatsVerbosity::Compact, true);
        let start = Instant::now();
        assert!(stats.due(start) && stats.panel.is_none());
        stats.take(snap.clone(), minute.clone(), start);
        for _ in 0..8 {
            let mut core = core_hud::panel(&snap, &minute, stats.tier, true);
            if let Some(core_hud::Panel::Grid(grid)) = &mut core {
                grid.foot.push(HudLine::new(Role::Muted, stats_hint(stats.tier)));
            }
            assert_eq!(stats.panel, core, "{:?}", stats.tier);
            assert_eq!(stats.panel.is_some(), stats.on());
            stats.cycle();
        }
        stats.opened = Some(start);
        assert!(!stats.due(start + WINDOW / 2) && stats.due(start + WINDOW));
        while stats.on() {
            stats.cycle();
        }
        assert!(!stats.due(start + WINDOW), "off");
        stats.cycle();
        assert!(!stats.due(Instant::now()), "turned on");
    }

    /// A shared screen takes the one slot; a lost wish is said; an honoured one or an older host is not.
    #[test]
    fn the_start_line_says_one_thing_about_the_screen() {
        let echo = |reason| Some(RoleEcho { role: None, reason });
        let second = Some(&ScreenWish::Second);
        let lost = pf_client_core::host_text::screen_wish_line(second, RoleReason::NotAllowed);
        assert!(lost.is_some());
        assert_eq!(screen_line(false, second, echo(RoleReason::NotAllowed)), lost);
        assert_eq!(screen_line(false, second, echo(RoleReason::AsAsked)), None);
        assert_eq!(screen_line(false, second, None), None, "an older host");
        assert_eq!(
            screen_line(true, second, echo(RoleReason::NotAllowed)).as_deref(),
            Some(pf_l10n::client::notice_shared_screen())
        );
    }

    /// A host that refused the game says so over the picture, once; a game the player got says
    /// nothing.
    #[test]
    fn a_refused_launch_is_said_once() {
        use punktfunk_core::quic::LaunchOutcomeKind;
        let refused = LaunchOutcome::new(LaunchOutcomeKind::Refused, "Quail is already running.");
        let mut told = None;
        assert_eq!(
            launch_line(&mut told, Some(refused.clone())).as_deref(),
            Some("Quail is already running.")
        );
        assert_eq!(launch_line(&mut told, Some(refused)), None, "once");
        assert_eq!(launch_line(&mut told, None), None);
        let started = LaunchOutcome::new(LaunchOutcomeKind::Spawned, "");
        assert_eq!(launch_line(&mut None, Some(started)), None);
    }
}
