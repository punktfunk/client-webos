//! Skia's GLES backend on the app's own SDL window.
//!
//! The window is `.opengl()` with no SDL renderer on it: this context is the only one, shared by
//! the console and the stream overlays (which clear it transparent for NDL's plane).

use anyhow::{anyhow, Result};
use skia_safe::gpu::{self, DirectContext, SurfaceOrigin};
use skia_safe::{ColorType, Surface};

const GL_RGBA8: u32 = 0x8058; // RGBA8888 framebuffer format

/// Skia's resource budget, a ceiling and not an allocation: the kit's TV floor, a screenful of
/// covers with room to spare. The G5's GPU memory is the app's own RAM, and the stream's decoder
/// needs what is left.
pub(crate) const GPU_CACHE_BYTES: usize = pf_console_ui::MIN_GPU_CACHE_BYTES;

pub(crate) struct ConsoleGl {
    // Field order is drop order: GPU resources must die before their GL context.
    surface: Option<(Surface, u32, u32)>,
    context: DirectContext,
    /// Preserved across menu entries to retain compiled shaders and glyph atlases.
    ctx: sdl3::video::GLContext,
    /// What the window's config actually granted, not what was asked for — Skia must be told
    /// the truth or it clips paths against a buffer that is not there.
    stencil: usize,
    /// Last interval handed to the driver, so only a CHANGE is pushed — see
    /// [`Self::set_swap_interval`].
    swap_vsync: Option<bool>,
}

impl Drop for ConsoleGl {
    fn drop(&mut self) {
        // Cached images can outlive this owner. Make their eventual drops safe too.
        if self.ctx.is_current() {
            self.context.release_resources_and_abandon();
        } else {
            // Not current (teardown order); GPU objects go with the context itself.
            self.context.abandon();
        }
    }
}

impl ConsoleGl {
    pub(crate) fn new(window: &sdl3::video::Window, video: &sdl3::VideoSubsystem) -> Result<Self> {
        let ctx = window
            .gl_create_context()
            .map_err(|e| anyhow!("console GL context: {e}"))?;
        // The interval is not set here: `console_flow::bring_up` sets it per caller (vsync in the
        // menu, immediate over a stream).
        let attr = video.gl_attr();
        let stencil = attr.stencil_size() as usize;
        tracing::info!(
            "console: GL context up — {:?}, alpha {} bits, stencil {stencil} bits",
            attr.context_profile(),
            attr.alpha_size(),
        );
        // Through SDL's resolver, not Skia's `new_native()`: the native assembler has no reason
        // to find webOS's loader, and SDL already knows it (proven by `tools/webos-glprobe`).
        // The resolver returns Option<FnPtr>; Skia wants a pointer, so None becomes null.
        let interface = gpu::gl::Interface::new_load_with(|name| {
            video
                .gl_get_proc_address(name)
                .map_or(std::ptr::null(), |f| f as *const std::ffi::c_void)
        })
        .ok_or_else(|| anyhow!("Skia: no GL interface from SDL's resolver"))?;
        let mut context = gpu::direct_contexts::make_gl(interface, None)
            .ok_or_else(|| anyhow!("Skia: DirectContext over GLES failed"))?;
        context.set_resource_cache_limit(GPU_CACHE_BYTES);
        tracing::info!("console: Skia GL context, {} MB budget", GPU_CACHE_BYTES >> 20);
        Ok(Self {
            ctx,
            context,
            surface: None,
            stencil,
            swap_vsync: None,
        })
    }

    /// Called on every console entry and overlay frame; a no-op while this context is current,
    /// which, as the window's only one, it stays once made so.
    pub(crate) fn make_current(&self, window: &sdl3::video::Window) -> Result<()> {
        if self.ctx.is_current() {
            return Ok(());
        }
        window
            .gl_make_current(&self.ctx)
            .map_err(|e| anyhow!("console: gl_make_current: {e}"))
    }

    /// Block the swap on the panel, or let it return immediately.
    ///
    /// The menus want the block — `gl_swap_window` is that loop's only sleep. **A stream overlay
    /// must not have it**: that swap runs on the thread forwarding input, so every notice, dial and
    /// stats panel would cost up to a refresh of input latency, and the overlay already paces
    /// itself (a pass every 16 ms, a frame only where something changed). Pushed only on a change:
    /// nothing else on the window sets it. Best-effort: a driver that refuses leaves the caller's
    /// cadence in charge.
    pub(crate) fn set_swap_interval(&mut self, video: &sdl3::VideoSubsystem, vsync: bool) {
        if self.swap_vsync == Some(vsync) {
            return;
        }
        let interval = if vsync {
            sdl3::video::SwapInterval::VSync
        } else {
            sdl3::video::SwapInterval::Immediate
        };
        match video.gl_set_swap_interval(interval) {
            Ok(()) => tracing::debug!("console: swap interval {}", if vsync { "vsync" } else { "immediate" }),
            Err(e) => tracing::debug!(
                "console: no {} swap interval ({e}) — pacing on the frame budget",
                if vsync { "vsync" } else { "immediate" },
            ),
        }
        self.swap_vsync = Some(vsync);
    }

    /// Re-wraps on drawable size change to keep Skia from clipping against a stale buffer.
    pub(crate) fn surface(&mut self, w: u32, h: u32) -> Result<&mut Surface> {
        if !matches!(self.surface, Some((_, sw, sh)) if sw == w && sh == h) {
            self.surface = None;
            let fb = gpu::gl::FramebufferInfo {
                fboid: 0,
                format: GL_RGBA8,
                protected: gpu::Protected::No,
            };
            let target = gpu::backend_render_targets::make_gl((w as i32, h as i32), None, self.stencil, fb);
            let surface = gpu::surfaces::wrap_backend_render_target(
                &mut self.context,
                &target,
                SurfaceOrigin::BottomLeft,
                ColorType::RGBA8888,
                None,
                None,
            )
            .ok_or_else(|| anyhow!("Skia: could not wrap the window framebuffer ({w}x{h})"))?;
            tracing::info!("console: drawing at {w}x{h}");
            self.surface = Some((surface, w, h));
        }
        // The branch above either returned an error or filled it.
        let surface = &mut self.surface.as_mut().expect("just wrapped").0;
        // Handed out at identity. The surface is cached by size and shared by the shell and the
        // stream overlays, so a canvas would otherwise carry whatever matrix the last one left.
        surface.canvas().reset_matrix();
        Ok(surface)
    }

    /// SDL still owns the swap. A failed flush loses only this frame, so its error is dropped.
    pub(crate) fn flush(&mut self) {
        let _ = self.context.flush_and_submit();
    }

    /// Hand the covers and glyph atlases back before a stream takes the GPU. The context and
    /// its compiled shaders stay, so returning to the console costs a re-upload, not the cold
    /// shader warm-up `ctx`'s doc describes.
    pub(crate) fn release_resources(&mut self) {
        self.surface = None;
        self.context.free_gpu_resources();
    }
}
