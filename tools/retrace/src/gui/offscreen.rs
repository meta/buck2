/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! The window drawn into a picture, with nothing shown on a screen.
//!
//! The window system gives a window nothing to draw into while the window is covered by
//! another window, minimized or on another desktop, and while the screen is off. What the
//! window would show is known all the same: a pass puts it out. Here that is drawn into a
//! texture, with the renderer that paints the window, and the texture is read back.

use std::sync::mpsc;
use std::time::Duration;

use eframe::egui;
use eframe::egui_wgpu;
use eframe::wgpu;

use crate::picture::Picture;

/// Draws what a pass of the window put out into a picture.
pub trait Draws: Send + Sync {
    /// The picture of what `output` holds to be drawn, at the window's size in pixels.
    /// `output` is what the pass of `ctx` that has just ended put out, and nothing has
    /// painted it yet.
    fn picture(&self, ctx: &egui::Context, output: &egui::FullOutput) -> Result<Picture, String>;

    /// Lets go of textures that a pass has done with. It is for a pass whose output goes to
    /// nobody else: whoever paints the window does this for the passes that it runs.
    fn free(&self, textures: &[egui::TextureId]);
}

/// How long the graphics card is given to hand a picture back.
const PATIENCE: Duration = Duration::from_secs(5);

/// Draws with the renderer that paints the window.
pub struct WithRenderer {
    /// The renderer that paints the window.
    pub renderer: egui_wgpu::RenderState,
    /// What that renderer was made with. A picture is drawn with one sample to a pixel and
    /// no depth, which is how the window has it made. A renderer that was made otherwise
    /// draws no picture here, and [`Draws::picture`] says so.
    pub made_with: egui_wgpu::RendererOptions,
    /// What is under everything that the window draws, as whoever paints the window has
    /// it: red, green, blue and how solid, each from 0 to 1.
    pub ground: [f32; 4],
}

impl Draws for WithRenderer {
    fn picture(&self, ctx: &egui::Context, output: &egui::FullOutput) -> Result<Picture, String> {
        let state = &self.renderer;
        let pixels_per_point = output.pixels_per_point;
        let size = ctx.viewport_rect().size() * pixels_per_point;
        let (width, height) = (size.x.round() as u32, size.y.round() as u32);
        // The graphics card is asked for nothing that it would refuse: what it refuses ends
        // the program.
        let blue_first = Asked {
            format: state.target_format,
            made_with: &self.made_with,
            width,
            height,
        }
        .blue_first(&state.device.limits())?;

        let mut renderer = state.renderer.write();
        // What this pass changed of the textures, the fonts' among them, is not with the
        // renderer yet: whoever paints the window hands it over after this. The same handed
        // over twice changes nothing.
        for (id, changes) in &output.textures_delta.set {
            for change in changes {
                if change.pos.is_some() && renderer.texture(id).is_none() {
                    return Err(NO_TEXTURE.to_owned());
                }
                renderer.update_texture(&state.device, &state.queue, *id, change);
            }
        }
        let shapes = ctx.tessellate(output.shapes.clone(), pixels_per_point);
        let screen = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [width, height],
            pixels_per_point,
        };
        let label = Some("a picture of the window");
        let mut encoder = state
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label });
        let from_callbacks =
            renderer.update_buffers(&state.device, &state.queue, &mut encoder, &shapes, &screen);
        let extent = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let texture = state.device.create_texture(&wgpu::TextureDescriptor {
            label,
            size: extent,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: state.target_format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let [red, green, blue, solid] = self.ground;
        let ground = wgpu::Color {
            r: f64::from(red),
            g: f64::from(green),
            b: f64::from(blue),
            a: f64::from(solid),
        };
        {
            let mut pass = encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label,
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(ground),
                            store: wgpu::StoreOp::Store,
                        },
                        depth_slice: None,
                    })],
                    ..Default::default()
                })
                .forget_lifetime();
            renderer.render(&mut pass, &shapes, &screen);
        }

        let stride = stride(width);
        let read = state.device.create_buffer(&wgpu::BufferDescriptor {
            label,
            size: (stride * height as usize) as u64,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &read,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(stride as u32),
                    rows_per_image: None,
                },
            },
            extent,
        );
        let submitted = state.queue.submit(
            from_callbacks
                .into_iter()
                .chain(std::iter::once(encoder.finish())),
        );
        drop(renderer);

        let not_back = |why: &dyn std::fmt::Display| {
            format!("the graphics card did not hand the picture back: {why}")
        };
        let (mapped, is_mapped) = mpsc::channel();
        read.slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                // nobody waits for it if this fails
                drop(mapped.send(result));
            });
        state
            .device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(submitted),
                timeout: Some(PATIENCE),
            })
            .map_err(|why| not_back(&why))?;
        is_mapped
            .try_recv()
            .map_err(|why| not_back(&why))?
            .map_err(|why| not_back(&why))?;
        let bytes = read
            .slice(..)
            .get_mapped_range()
            .map_err(|why| not_back(&why))?;
        let rgb = rgb(&bytes, width as usize, stride, blue_first);
        drop(bytes);
        read.unmap();
        Picture::new(width as usize, height as usize, rgb).ok_or_else(|| NO_SIZE.to_owned())
    }

    fn free(&self, textures: &[egui::TextureId]) {
        let mut renderer = self.renderer.renderer.write();
        for texture in textures {
            renderer.free_texture(texture);
        }
    }
}

/// How many bytes a row of a picture of `width` pixels is copied out of a texture as: a
/// whole number of as many as rows are lined up by.
fn stride(width: u32) -> usize {
    let row = width as usize * 4;
    row.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as usize)
}

/// What a graphics card is asked for a picture.
struct Asked<'a> {
    /// How the window is drawn.
    format: wgpu::TextureFormat,
    /// What the renderer that paints the window was made with.
    made_with: &'a egui_wgpu::RendererOptions,
    /// The size of the picture, in pixels.
    width: u32,
    height: u32,
}

impl Asked<'_> {
    /// Whether the card hands back blue first, where a card with these `limits` draws this
    /// and hands it back at all. Where it does not, why there is no picture.
    fn blue_first(&self, limits: &wgpu::Limits) -> Result<bool, String> {
        let blue_first = match self.format {
            wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Rgba8UnormSrgb => false,
            wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Bgra8UnormSrgb => true,
            other => {
                return Err(format!(
                    "the window is drawn as {other:?}, which no picture is read from here"
                ));
            }
        };
        // none and one both say that a pixel is drawn once
        let samples = self.made_with.msaa_samples.max(1);
        if samples > 1 {
            return Err(format!(
                "the window is drawn with {samples} samples to a pixel, and a picture is                  drawn here with one"
            ));
        }
        if let Some(depth) = self.made_with.depth_stencil_format {
            return Err(format!(
                "the window is drawn with a depth of {depth:?}, and a picture is drawn here                  with none"
            ));
        }
        let (width, height) = (self.width, self.height);
        if width == 0 || height == 0 {
            return Err(NO_SIZE.to_owned());
        }
        let longest = limits.max_texture_dimension_2d;
        let handed_back = stride(width) as u64 * u64::from(height);
        if width > longest || height > longest || handed_back > limits.max_buffer_size {
            return Err(format!(
                "the window is {width} by {height} pixels, which is more than its graphics                  card draws a picture of: make the window smaller"
            ));
        }
        Ok(blue_first)
    }
}

/// Why there is no picture of a window of no width or no height.
const NO_SIZE: &str = "the window has no size to draw a picture at";

/// Why there is no picture where a pass changed part of a texture that the renderer was
/// never handed whole.
const NO_TEXTURE: &str = "the window's renderer does not have all that the window is drawn with yet: ask again in a \
     moment";

/// The red, green and blue of each pixel that a graphics card handed back as `bytes`: rows
/// of `stride` bytes each, of which the first `width` pixels of four bytes are the picture.
/// The card has red first or, with `blue_first`, blue.
fn rgb(bytes: &[u8], width: usize, stride: usize, blue_first: bool) -> Vec<u8> {
    bytes
        .chunks_exact(stride)
        .flat_map(|row| row[..width * 4].as_chunks::<4>().0)
        .flat_map(|&[first, green, third, _]| {
            if blue_first {
                [third, green, first]
            } else {
                [first, green, third]
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A card hands a picture back in rows that are longer than the picture is wide, with
    /// red first or blue first. Either way the picture is its red, green and blue, and
    /// nothing of what the rows are filled up with.
    #[test]
    fn what_a_card_hands_back_is_read_as_red_green_and_blue() {
        // two pixels to a row, in rows of twelve bytes: four that are no pixel
        let red_first = [
            [1, 2, 3, 255, 4, 5, 6, 255, 90, 91, 92, 93],
            [7, 8, 9, 255, 10, 11, 12, 255, 94, 95, 96, 97],
        ]
        .concat();
        assert_eq!(
            rgb(&red_first, 2, 12, false),
            [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]
        );
        let blue_first = [
            [3, 2, 1, 255, 6, 5, 4, 255, 90, 91, 92, 93],
            [9, 8, 7, 255, 12, 11, 10, 255, 94, 95, 96, 97],
        ]
        .concat();
        assert_eq!(
            rgb(&blue_first, 2, 12, true),
            [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]
        );
    }

    /// The manual says how long the graphics card is given.
    #[test]
    fn the_manual_says_how_long_the_card_is_given() {
        let says = format!(
            "does not hand the picture back within {} seconds",
            PATIENCE.as_secs()
        );
        // the manual's lines are broken where they are full
        let manual = crate::drive::MANUAL.replace('\n', " ");
        assert!(manual.contains(&says), "docs/driving.md: {says}");
    }

    /// A graphics card that is asked for what it does not do ends the program. So it is
    /// not asked: there is no picture, and why is said.
    #[test]
    fn a_card_is_asked_for_nothing_that_it_would_refuse() {
        let plain = egui_wgpu::RendererOptions::default();
        let limits = wgpu::Limits {
            max_texture_dimension_2d: 8192,
            max_buffer_size: 1 << 28,
            ..Default::default()
        };
        let asked = |format, made_with: &egui_wgpu::RendererOptions, width, height| {
            Asked {
                format,
                made_with,
                width,
                height,
            }
            .blue_first(&limits)
        };
        let red_first = wgpu::TextureFormat::Rgba8Unorm;
        assert_eq!(asked(red_first, &plain, 3000, 1900), Ok(false));
        assert_eq!(
            asked(wgpu::TextureFormat::Bgra8UnormSrgb, &plain, 3000, 1900),
            Ok(true)
        );
        let why = asked(wgpu::TextureFormat::Rgba16Float, &plain, 3000, 1900).unwrap_err();
        assert!(why.contains("Rgba16Float"), "{why}");

        // One sample to a pixel is said as none or as one.
        let once = egui_wgpu::RendererOptions {
            msaa_samples: 1,
            ..plain
        };
        assert_eq!(asked(red_first, &once, 3000, 1900), Ok(false));
        let four = egui_wgpu::RendererOptions {
            msaa_samples: 4,
            ..plain
        };
        let why = asked(red_first, &four, 3000, 1900).unwrap_err();
        assert!(why.contains("4 samples to a pixel"), "{why}");
        let deep = egui_wgpu::RendererOptions {
            depth_stencil_format: Some(wgpu::TextureFormat::Depth32Float),
            ..plain
        };
        let why = asked(red_first, &deep, 3000, 1900).unwrap_err();
        assert!(why.contains("a depth of Depth32Float"), "{why}");

        assert_eq!(asked(red_first, &plain, 0, 1900), Err(NO_SIZE.to_owned()));
        assert_eq!(asked(red_first, &plain, 3000, 0), Err(NO_SIZE.to_owned()));

        // As wide and as tall as the card draws, and no wider or taller.
        assert_eq!(asked(red_first, &plain, 8192, 8192), Ok(false));
        for (width, height) in [(8193, 10), (10, 8193)] {
            let why = asked(red_first, &plain, width, height).unwrap_err();
            assert!(
                why.starts_with(&format!("the window is {width} by {height} pixels")),
                "{why}"
            );
        }
        // And no more than it hands back at once. A row of 8,190 pixels is handed back as
        // 32,768 bytes: 8,192 such rows are all that it hands back, and 8,193 too many.
        let large = wgpu::Limits {
            max_texture_dimension_2d: 16384,
            ..limits.clone()
        };
        let asked_of_large = |height| {
            Asked {
                format: red_first,
                made_with: &plain,
                width: 8190,
                height,
            }
            .blue_first(&large)
        };
        assert_eq!(asked_of_large(8192), Ok(false));
        let why = asked_of_large(8193).unwrap_err();
        assert!(why.contains("8190 by 8193 pixels"), "{why}");
    }
}
