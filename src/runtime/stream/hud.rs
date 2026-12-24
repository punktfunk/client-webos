//! What the stream draws over the video: the stats card, the log tail, the toast, the exit hint
//! and the dial, all on one transparent pass over NDL's punch-through plane.
//!
//! The window is never shown/hidden (that crashed an earlier attempt, see docs/NOTES.md), so
//! these draw onto the transparent stream window via per-pixel alpha, and the last one leaving
//! has to wipe what it left behind.

use super::*;
use punktfunk_core::hud::{self as core_hud, Extra, HudCorner, HudLine, Role, StatsSnapshot, StatsVerbosity};
use punktfunk_core::quic::v2::hello::{RoleEcho, ScreenEcho, ScreenWish};
use punktfunk_core::quic::LaunchOutcome;

/// One frame of the dial's animation. The loop runs every 2 ms; the ring needs no more than 60 Hz.
const RING_FRAME: Duration = Duration::from_millis(16);
/// How long a freeze-until-reanchor hold must last before the toast names it. An RFI recovery
/// lifts a hold within a round trip and the startup capacity probe's own loss clears at the
/// burst's end; a toast for those flashed on every blip and said nothing the picture did not.
const HOLD_TOAST_AFTER: Duration = Duration::from_millis(300);
/// How long the "can't keep up" line stays up, and how soon it returns while that is still so.
const BEHIND_HOLD: Duration = Duration::from_secs(12);
const BEHIND_REPEAT: Duration = Duration::from_secs(30);
/// The exit hint's time on screen before it fades, and the fade: six seconds in all.
const EXIT_HINT_HOLD: Duration = Duration::from_millis(5_400);
const EXIT_HINT_FADE: Duration = Duration::from_millis(600);

/// The overlays' state across ticks.
pub(super) struct Hud {
    /// The stats card's tier. Green cycles it, session-only.
    tier: StatsVerbosity,
    /// Whether the card is wanted. The pumps read the diagnostics flag too — with nothing on
    /// glass to show them, the video thread skips every counter the overlay is the only reader
    /// of — and that flag is DERIVED from [`Self::fade`] each frame rather than set alongside
    /// this, so there is one writer and no second copy of the state to keep in step.
    enabled: bool,
    advanced: bool,
    /// Top right until the player picks a corner; the size multiplies the display's.
    corner: HudCorner,
    scale: f32,
    /// Fades in/out on the same curve as the toast — see `ModalFade::visibility_alpha`.
    fade: overlay::fade::ModalFade<()>,
    /// The stats card's lines, rebuilt from the core's window once a second (and on a tier
    /// change), and drawn as they stand between.
    lines: Vec<HudLine>,
    snap: Option<StatsSnapshot>,
    built_at: Option<Instant>,
    /// CPU ticks at the last snapshot, for the card's CPU line.
    prev_cpu: Option<(u64, Instant)>,
    /// Transient toasts.
    notif: overlay::Notification,
    /// When the one-line exit hint went up, if Settings asks for it.
    exit_hint_at: Option<Instant>,
    /// When the current freeze-until-reanchor hold began (`stats.holding`, see `session::pump`),
    /// and whether it has been announced — see [`HOLD_TOAST_AFTER`].
    hold_since: Option<Instant>,
    hold_toasted: bool,
    /// The bitrate the player fixed; 0 is Automatic.
    pinned_kbps: u32,
    /// When [`Hud::note_behind`] last spoke.
    behind_told: Option<Instant>,
    /// The host's last launch verdict the toast read ([`launch_line`]).
    launch_told: Option<LaunchOutcome>,
    /// Catches the last overlay's fade-out edge so the canvas gets wiped once; the stats and
    /// log cards redraw at their own slower cadence. Also set by a wipe that could not draw.
    was_active: bool,
    last: Option<Instant>,
    /// One line per streak of undrawable frames — see `overlay::drawn`.
    warned: bool,
    log_rows: overlay::LogRows,
    ring_drawn: u64,
    ring_drawn_at: Instant,
}

impl Hud {
    /// The overlays a stream starts with, the screen's start line ([`screen_line`]) among them.
    /// `initial_wipe` is the stream's first clear, which stays owed when it could not draw.
    pub(super) fn new(settings: &store::Settings, connected: &session::Connected, initial_wipe: Result<()>) -> Self {
        let tier = settings.stats_verbosity();
        let enabled = tier != StatsVerbosity::Off;
        // The session starts where the setting says; the dial flips it from there.
        connected.client.set_invert_scroll(settings.invert_scroll);
        connected.stats().set_diagnostics(enabled);
        connected.set_hud_enabled(enabled);
        let mut fade = overlay::fade::ModalFade::<()>::overlay();
        if enabled {
            fade.open();
        }
        let mut warned = false;
        let was_active = !overlay::drawn(initial_wipe, &mut warned);
        let mut notif = overlay::Notification::new();
        let shared = connected.client.screen() == Some(&ScreenEcho::Shared);
        let wish = ScreenWish::parse(&settings.host_screen);
        if let Some(line) = screen_line(shared, wish.as_ref(), connected.client.role()) {
            notif.show(line);
        }
        Self {
            tier,
            enabled,
            advanced: settings.advanced_stats,
            corner: settings.hud_corner(HudCorner::TopRight),
            scale: core_hud::stats_scale(settings.stats_scale_pct),
            fade,
            lines: Vec::new(),
            snap: None,
            built_at: None,
            prev_cpu: None,
            notif,
            // The one-line exit hint, from the first frame of the stream.
            exit_hint_at: settings.exit_hint.then(Instant::now),
            hold_since: None,
            hold_toasted: false,
            pinned_kbps: settings.bitrate_kbps,
            behind_told: None,
            launch_told: None,
            was_active,
            last: None,
            warned,
            log_rows: overlay::LogRows::default(),
            ring_drawn: 0,
            ring_drawn_at: Instant::now(),
        }
    }

    pub(super) fn tier(&self) -> StatsVerbosity {
        self.tier
    }

    /// The next stats tier (green, or the dial).
    pub(super) fn cycle_stats(&mut self) {
        self.tier = self.tier.next();
        let was_enabled = self.enabled;
        self.enabled = self.tier != StatsVerbosity::Off;
        self.redraw_now();
        if self.enabled && !was_enabled {
            self.fade.reopen();
        } else if !self.enabled {
            self.fade.close(());
        }
        // A fading-out card keeps its last lines; a visible one re-renders at once.
        if let (true, Some(snap)) = (self.enabled, &self.snap) {
            self.lines = core_hud::format(snap, self.tier, self.advanced);
        }
    }

    /// Draw on the next tick rather than at the cadence.
    pub(super) fn redraw_now(&mut self) {
        self.last = None;
    }

    /// Connection-issue toast, once per hold that outlasts [`HOLD_TOAST_AFTER`] — the same
    /// "network trouble" signal the stats overlay's "Beat" line reads, visible without the
    /// overlay open. No matching "recovered" toast: the picture resuming is that signal.
    pub(super) fn note_hold(&mut self, holding: bool) {
        if holding {
            let since = *self.hold_since.get_or_insert_with(Instant::now);
            if !self.hold_toasted && since.elapsed() >= HOLD_TOAST_AFTER {
                self.hold_toasted = true;
                tracing::warn!("connection issues detected (freeze-until-reanchor)");
                self.notif.show(pf_l10n::console::console_notice_recovering());
                self.redraw_now();
            }
        } else {
            self.hold_since = None;
            self.hold_toasted = false;
        }
    }

    /// The decoder is behind the stream (`ndl::v2::backlog`): names what to lower, again every
    /// [`BEHIND_REPEAT`] while it lasts.
    pub(super) fn note_behind(&mut self, client: &punktfunk_core::client::NativeClient) {
        if self.behind_told.is_some_and(|at| at.elapsed() < BEHIND_REPEAT) {
            return;
        }
        self.behind_told = Some(Instant::now());
        let mode = client.mode();
        let line = match self.pinned_kbps {
            0 => pf_l10n::client::notice_falling_behind(mode.width, mode.height),
            kbps => pf_l10n::client::notice_pin_unsustainable(kbps / 1000),
        };
        self.notif.show_for(line, BEHIND_HOLD);
        self.redraw_now();
    }

    /// The host's line for a launch it refused or could not start, once per verdict. A game the
    /// player got says nothing.
    pub(super) fn note_launch(&mut self, now: Option<LaunchOutcome>) {
        if let Some(line) = launch_line(&mut self.launch_told, now) {
            tracing::info!("stream: launch notice: {line}");
            self.notif.show(line);
            self.redraw_now();
        }
    }

    /// Whether a frame drew — see `overlay::drawn`.
    pub(super) fn drawn(&mut self, result: Result<()>) -> bool {
        overlay::drawn(result, &mut self.warned)
    }

    /// Clears the window, so a frame that is done does not stick over the video. One that could
    /// not draw stays owed: [`Self::draw`] retries it while nothing else is shown.
    pub(super) fn wipe(&mut self, cx: &mut Cx<'_>) -> bool {
        let wipe = overlay::wipe(cx.gl, cx.window, cx.fonts);
        let wiped = self.drawn(wipe);
        self.was_active |= !wiped;
        wiped
    }

    /// The overlays' pass, while the stop dialog has no frame of its own on screen
    /// (`dialog_shown`). Stats and log share one clear/execute/present so neither erases the
    /// other's tile.
    pub(super) fn draw(&mut self, cx: &mut Cx<'_>, ring: &mut pf_console_ui::Ring, dialog_shown: bool) {
        // `log_overlay_lines()` deferred to the throttled block below, not called every
        // ~2ms tick — it locks the same mutex log writes contend on ~500x/s.
        // Only the alpha here: the text is borrowed inside the draw, past the redraw gate.
        let notif_active = !dialog_shown && self.notif.frame().is_some();
        let hint_frame = self
            .exit_hint_at
            .filter(|_| !dialog_shown)
            .and_then(|at| overlay::fade::hold_alpha(at, EXIT_HINT_HOLD, EXIT_HINT_FADE));
        // Fade in/out on the toast's curve instead of cutting instantly; `visibility_alpha`
        // keeps returning `Some` through the close fade after the toggle itself flips off.
        let stats_alpha = self.fade.visibility_alpha(self.enabled);
        // The counters follow what is VISIBLE, fade included — stopping them at the toggle
        // freezes the figures for the last frames of the fade-out.
        cx.connected.stats().set_diagnostics(stats_alpha.is_some());
        cx.connected.set_hud_enabled(stats_alpha.is_some());
        let log_overlay_on = log_overlay_state() != LogOverlayState::Off;
        let ring_damage = ring.damage();
        let ring_visible = ring_damage != 0;
        let active = stats_alpha.is_some() || log_overlay_on || notif_active || ring_visible || hint_frame.is_some();
        if self.was_active && !active {
            // Nothing else clears this window when the last overlay disappears.
            // A wipe that could not draw stays owed, so the next tick tries it again.
            self.was_active = !self.wipe(cx);
        } else {
            self.was_active = active;
        }
        // A fade in flight needs frequent frames; steady-state stats/log are fine at ~2Hz.
        let fading = notif_active || hint_frame.is_some() || self.fade.is_animating();
        let redraw_interval = if fading {
            Duration::from_millis(33)
        } else {
            Duration::from_millis(500)
        };
        let ring_due = ring_visible && ring_damage != self.ring_drawn && self.ring_drawn_at.elapsed() >= RING_FRAME;
        if !(active && !dialog_shown && (ring_due || self.last.is_none_or(|t| t.elapsed() >= redraw_interval))) {
            return;
        }
        self.last = Some(Instant::now());
        let ring_dt = self.ring_drawn_at.elapsed().as_secs_f64();
        self.ring_drawn_at = Instant::now();
        self.ring_drawn = ring_damage;
        // The core window closes once a second: every rate it reports is per window.
        if self.enabled && self.built_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
            self.built_at = Some(Instant::now());
            let mut snap = cx.connected.hud_snapshot();
            snap.extras = tv_extras(cx.connected, &mut self.prev_cpu);
            self.lines = core_hud::format(&snap, self.tier, self.advanced);
            self.snap = Some(snap);
        }
        let log_lines = log_overlay_lines();
        let exit_hint = hint_frame.map(|alpha| (exit_hint_text(cx.pads), alpha));
        let (lines, tier, corner, scale) = (&self.lines, self.tier, self.corner, self.scale);
        let log_rows = &mut self.log_rows;
        let notif_frame = if notif_active { self.notif.frame() } else { None };
        let frame = overlay::frame(
            cx.gl,
            cx.window,
            cx.fonts,
            cx.ui,
            cx.display,
            overlay::TRANSPARENT,
            |f| {
                if let Some(alpha) = stats_alpha {
                    overlay::stats(f, lines, &stats_hint(tier), alpha, corner, scale);
                }
                if let Some(lines) = log_lines {
                    overlay::log(f, log_rows, lines);
                }
                if let Some((text, alpha)) = notif_frame {
                    overlay::toast(f, text, alpha);
                }
                if let Some((text, alpha)) = &exit_hint {
                    overlay::exit_hint(f, text, *alpha);
                }
                if ring_visible {
                    ring.render(f.canvas, f.ui, f.w as u32, f.h as u32, f.k, f.fonts, ring_dt);
                }
            },
        );
        self.drawn(frame);
    }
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
    use punktfunk_core::quic::v2::hello::RoleReason;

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
