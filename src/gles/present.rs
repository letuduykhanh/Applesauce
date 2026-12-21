/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! Utilities for presenting frames to the window using an abstract OpenGL ES
//! implementation.

use super::gles11_raw as gles11; // constants and types only
use super::GLES;
use crate::matrix::Matrix;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Milliseconds (since [PROCESS_START]) when a primary counter last reported.
static LAST_PRIMARY_REPORT_MS: AtomicU64 = AtomicU64::new(0);
static PROCESS_START: OnceLock<Instant> = OnceLock::new();
/// A secondary counter reports only if no primary one has for this long.
const SECONDARY_QUIET_MS: u64 = 2500;

fn now_ms() -> u64 {
    PROCESS_START.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1
}

/// Frames counted by primary counters, i.e. frames the game itself presented.
pub static GAME_FRAMES: AtomicU32 = AtomicU32::new(0);

pub struct FpsCounter {
    time: std::time::Instant,
    frames: u32,
    /// A primary counter counts frames the game presents (an EAGL context). A
    /// secondary one counts compositor passes and only supplies the displayed
    /// FPS when no primary counter has, so the two never alternate on screen.
    primary: bool,
}
impl FpsCounter {
    pub fn start() -> Self {
        FpsCounter {
            time: Instant::now(),
            frames: 0,
            primary: true,
        }
    }

    pub fn start_secondary() -> Self {
        FpsCounter {
            primary: false,
            ..Self::start()
        }
    }

    pub fn count_frame(&mut self, label: std::fmt::Arguments<'_>, log_output: bool) {
        self.frames += 1;
        crate::debug::FRAMES.fetch_add(1, Ordering::Relaxed);
        if self.primary {
            GAME_FRAMES.fetch_add(1, Ordering::Relaxed);
        }
        let now = Instant::now();
        let duration = now - self.time;
        if duration >= Duration::from_secs(1) {
            self.time = now;
            let fps = std::mem::take(&mut self.frames) as f32 / duration.as_secs_f32();
            #[cfg(target_os = "ios")]
            {
                let now = now_ms();
                if self.primary {
                    LAST_PRIMARY_REPORT_MS.store(now, Ordering::Relaxed);
                    crate::report_host_fps(fps);
                } else if now.saturating_sub(LAST_PRIMARY_REPORT_MS.load(Ordering::Relaxed))
                    > SECONDARY_QUIET_MS
                {
                    crate::report_host_fps(fps);
                }
            }
            if log_output {
                echo!("touchHLE: {} FPS: {:.2}", label, fps);
            }
        }
    }
}

/// Whether the host asked for edge fill (`TOUCHHLE_EDGE_FILL=1`, set by the iOS
/// app's Fill Side Bars setting). Cached because the draw runs every frame;
/// [refresh_edge_fill] re-reads it at the start of each game, since the iOS
/// host process outlives a single game.
static EDGE_FILL: AtomicBool = AtomicBool::new(false);

pub fn refresh_edge_fill() {
    let on = std::env::var_os("TOUCHHLE_EDGE_FILL").is_some_and(|v| v == "1");
    EDGE_FILL.store(on, Ordering::Relaxed);
    echo!("touchHLE: edge fill is {}", if on { "on" } else { "off" });
}

fn edge_fill_enabled() -> bool {
    EDGE_FILL.load(Ordering::Relaxed)
}

/// Present the the latest frame (e.g. the app's splash screen or rendering
/// output), provided as a texture bound to `GL_TEXTURE_2D`, by drawing it on
/// the window. It may be rotated, scaled and/or letterboxed as necessary. The
/// virtual cursor is also drawn if it should be currently visible.
///
/// The provided context must be current.
pub unsafe fn present_frame(
    gles: &mut dyn GLES,
    viewport: (u32, u32, u32, u32),
    rotation_matrix: Matrix<2>,
    virtual_cursor_visible_at: Option<(f32, f32, bool)>,
) {
    // While this is a generic utility, it is closely tied to
    // crate::frameworks::opengles::eagl::present_renderbuffer, which handles
    // backing up and restoring OpenGL ES state that this function might touch,
    // so these need to be updated in tandem.

    use gles11::types::*;

    // Edge fill: on a screen wider than the app, pillarbox bars sit either
    // side of the viewport. Draw into the whole window instead and sample the
    // texture past its left and right edges with clamp-to-edge, so the picture
    // keeps its true aspect ratio and the bars show its edge pixels. The
    // viewport handed in stays the picture's region (input and the cursor use it).
    let edge_fill_k = if edge_fill_enabled() && viewport.0 > 0 && viewport.1 == 0 && viewport.2 > 0 {
        Some(viewport.2 as f32 / (viewport.2 + 2 * viewport.0) as f32)
    } else {
        None
    };

    if edge_fill_k.is_some() {
        log_once!("edge fill: drawing the picture across the whole window [this log will only be shown once]");
    }

    // Draw the quad
    if edge_fill_k.is_some() {
        gles.Viewport(0, 0, (viewport.2 + 2 * viewport.0) as _, viewport.3 as _);
    } else {
        gles.Viewport(
            viewport.0 as _,
            viewport.1 as _,
            viewport.2 as _,
            viewport.3 as _,
        );
    }
    gles.ClearColor(0.0, 0.0, 0.0, 1.0);
    gles.Clear(gles11::COLOR_BUFFER_BIT | gles11::DEPTH_BUFFER_BIT | gles11::STENCIL_BUFFER_BIT);
    gles.BindBuffer(gles11::ARRAY_BUFFER, 0);
    // Stretch the full rendered frame to fill the active host viewport.
    //
    // This does NOT crop or shift the texture. The whole renderbuffer is
    // sampled from normal 0..1 texture coordinates and mapped to a full-screen
    // quad. This is the correct "fill the current window" behavior for
    // PotatoGold-style landscape tests.
    if std::env::var_os("TOUCHHLE_PRESENT_STRETCH_TO_VIEWPORT").is_some() {
        log_once!(
            "TOUCHHLE_PRESENT_STRETCH_TO_VIEWPORT=1: stretching full rendered frame to the active viewport [this log will only be shown once]"
        );
    }

    let vertices: [f32; 12] = [
        -1.0, -1.0, -1.0, 1.0, 1.0, -1.0, 1.0, -1.0, -1.0, 1.0, 1.0, 1.0,
    ];
    gles.EnableClientState(gles11::VERTEX_ARRAY);
    gles.VertexPointer(2, gles11::FLOAT, 0, vertices.as_ptr() as *const GLvoid);
    // With edge fill the quad spans the whole window, so its horizontal texture
    // range reaches past 0..1 by the width of the bars.
    let (u0, u1) = match edge_fill_k {
        Some(k) => (0.5 - 0.5 / k, 0.5 + 0.5 / k),
        None => (0.0, 1.0),
    };
    let mut tex_coords: [f32; 12] = [
        u0, 0.0,
        u0, 1.0,
        u1, 0.0,
        u1, 0.0,
        u0, 1.0,
        u1, 1.0,
    ];
    #[cfg(target_os = "ios")]
    for coords in tex_coords.chunks_exact_mut(2) {
        let transformed = rotation_matrix.transform([coords[0] - 0.5, coords[1] - 0.5]);
        coords[0] = transformed[0] + 0.5;
        coords[1] = transformed[1] + 0.5;
    }
    gles.EnableClientState(gles11::TEXTURE_COORD_ARRAY);
    gles.TexCoordPointer(2, gles11::FLOAT, 0, tex_coords.as_ptr() as *const GLvoid);
    #[cfg(not(target_os = "ios"))]
    {
    // Apply the device-rotation matrix to the TEXTURE matrix, but rotate
    // around the centre of the tex coord square (0.5, 0.5) instead of the
    // origin. The naive `LoadMatrixf(rotation_matrix)` rotates around (0, 0),
    // which sends standard [0, 1]² UVs out of range — e.g. for a 90° rotation
    // (v, -u) reaches v' = -u ∈ [-1, 0]. On lenient drivers (Mesa, Apple
    // PowerVR) GL_REPEAT wrap quietly maps that back into [0, 1], but
    // strict drivers (Qualcomm Adreno's native ES 1.1 path) treat the
    // resulting sample of an NPOT texture (renderbuffer is typically
    // 320x480) as undefined and produce a mangled / black presented
    // frame. Pre- and post-translating by (0.5, 0.5) keeps tex coords in
    // [0, 1]² for any 90°/180°/270°/identity device rotation while
    // producing the same visual output as before on lenient drivers.
    let r = Matrix::<4>::from(&rotation_matrix);
    let to_center = Matrix::<4>::translate_3d(-0.5, -0.5, 0.0);
    let from_center = Matrix::<4>::translate_3d(0.5, 0.5, 0.0);
    // Note: Matrix::multiply(&other) computes `other · self` in
    // linear-algebra terms (other is applied AFTER self), so to get
    // `from_center · r · to_center` we chain in the order
    // to_center.multiply(&r).multiply(&from_center).
    let centered_rotation = to_center.multiply(&r).multiply(&from_center);
    gles.MatrixMode(gles11::TEXTURE);
    gles.LoadMatrixf(centered_rotation.columns().as_ptr() as *const _);
    }
    #[cfg(target_os = "ios")]
    {
    gles.MatrixMode(gles11::TEXTURE);
    gles.LoadIdentity();
    }
    gles.Enable(gles11::TEXTURE_2D);
    if edge_fill_k.is_some() {
        gles.TexParameteri(gles11::TEXTURE_2D, gles11::TEXTURE_WRAP_S, gles11::CLAMP_TO_EDGE as _);
        gles.TexParameteri(gles11::TEXTURE_2D, gles11::TEXTURE_WRAP_T, gles11::CLAMP_TO_EDGE as _);
    }
    gles.DrawArrays(gles11::TRIANGLES, 0, 6);
    if edge_fill_k.is_some() {
        // The cursor below is positioned in the picture's own viewport.
        gles.Viewport(
            viewport.0 as _,
            viewport.1 as _,
            viewport.2 as _,
            viewport.3 as _,
        );
    }
    // clean this up so we don't need to worry about it in e.g. Core Animation
    gles.LoadIdentity();

    // Display virtual cursor
    if let Some((x, y, pressed)) = virtual_cursor_visible_at {
        let (vx, vy, vw, vh) = viewport;
        let x = x - vx as f32;
        let y = y - vy as f32;

        gles.DisableClientState(gles11::TEXTURE_COORD_ARRAY);
        gles.Disable(gles11::TEXTURE_2D);

        gles.Enable(gles11::BLEND);
        gles.BlendFunc(gles11::ONE, gles11::ONE_MINUS_SRC_ALPHA);
        gles.Color4f(0.0, 0.0, 0.0, if pressed { 2.0 / 3.0 } else { 1.0 / 3.0 });

        let radius = 10.0;

        let mut vertices = vertices;
        for i in (0..vertices.len()).step_by(2) {
            vertices[i] = (vertices[i] * radius + x) / (vw as f32 / 2.0) - 1.0;
            vertices[i + 1] = 1.0 - (vertices[i + 1] * radius + y) / (vh as f32 / 2.0);
        }
        gles.VertexPointer(2, gles11::FLOAT, 0, vertices.as_ptr() as *const GLvoid);
        gles.DrawArrays(gles11::TRIANGLES, 0, 6);
    }
}
