// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

//! The extract-frame sheet: the frame under the playhead, saved as a still
//! picture at a chosen resolution and image format.
//!
//! Like the export sheet it opens on the timeline's own size, offers the
//! same resolution ladder with a typed custom frame, and writes to the
//! project's export folder (or the Browse pick remembered for it). The
//! picture is rendered at the chosen size with the titles painted at that
//! size, so a 4K still of an HD edit is sharp rather than an upscaled
//! monitor frame.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use concat_core::Halt;
use concat_host::preview::FrameSpec;
use slint::{ModelRc, SharedString, VecModel};

use crate::doc_view;
use crate::format::{bytes, frames_timecode};
use crate::host::spawn_export;
use crate::i18n::{t, tf};
use crate::panes::export::{ExportPane, Resolution, file_name, original_size, showing_frame};
use crate::panes::Msg;
use crate::platform;
use crate::studio::{Studio, custom_frame, home_folder};
use crate::ui::{FrameData, FramePhase};

/// The picture formats a still can be written as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameFormat {
    /// Lossless, keeps the canvas's alpha.
    Png,
    /// Lossy, no alpha; the quality setting applies.
    Jpeg,
    /// Uncompressed, no alpha.
    Bmp,
}

impl FrameFormat {
    /// Every format, in the picker's order.
    const ALL: [Self; 3] = [Self::Png, Self::Jpeg, Self::Bmp];

    fn from_index(index: i32) -> Self {
        Self::ALL[(index.max(0) as usize).min(Self::ALL.len() - 1)]
    }

    fn index(self) -> usize {
        Self::ALL.iter().position(|format| *format == self).unwrap_or(0)
    }

    /// The file extension, without the dot.
    fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::Bmp => "bmp",
        }
    }

    /// Whether the format keeps a transparent canvas's alpha.
    fn keeps_alpha(self) -> bool {
        matches!(self, Self::Png)
    }

    /// Whether the quality field applies to it.
    fn lossy(self) -> bool {
        matches!(self, Self::Jpeg)
    }
}

/// Everything that can happen to the extract-frame sheet.
#[derive(Clone, Debug)]
pub enum FrameMsg {
    /// The tray's extract-frame button.
    Open,
    /// The sheet is dismissed.
    Close,
    NameEdited(String),
    /// A rung of the resolution ladder, or one past its end for Custom.
    ResolutionChanged(i32),
    CustomWidth(f32),
    CustomHeight(f32),
    /// One of `FrameFormat::ALL`.
    FormatChanged(i32),
    /// JPEG quality, 1..=100.
    QualityChanged(f32),
    /// Pick the destination folder.
    Browse,
    /// The folder the picker answered with.
    FolderChosen(String),
    /// Show the finished file in the file manager.
    Reveal,
    Start,
    /// Start over a file already there: the confirmation sheet's answer.
    Overwrite,
    /// Back to the form after a finished or failed extraction.
    Again,
    /// The worker is done: the file written, or why not.
    Finished(Result<String, Halt>),
}

/// The extract-frame sheet's state.
pub struct FramePane {
    pub open: bool,
    /// The file name, without folder or extension.
    pub name: String,
    /// The folder the picture is written to.
    pub folder: String,
    /// The resolution picked: the original video's own, a rung of the
    /// ladder, or the typed frame in `custom_size`.
    pub resolution: Resolution,
    /// The frame typed when the ladder's last row (Custom) is picked.
    pub custom_size: (u32, u32),
    /// Index into `FrameFormat::ALL`.
    pub format: usize,
    /// JPEG quality, 1..=100.
    pub quality: u8,
    /// The instant captured when the sheet opened, in seconds.
    pub at: f32,
    pub phase: FramePhase,
    pub message: String,
    /// Where the finished file is, for Reveal.
    pub written: String,
    /// How big the finished file came out, read off the disk.
    written_bytes: u64,
}

impl Default for FramePane {
    fn default() -> Self {
        Self {
            open: false,
            name: "frame".into(),
            folder: home_folder("Pictures"),
            resolution: Resolution::Original,
            custom_size: (1920, 1080),
            format: 0,
            quality: 92,
            at: 0.0,
            phase: FramePhase::Idle,
            message: String::new(),
            written: String::new(),
            written_bytes: 0,
        }
    }
}

impl FramePane {
    /// Applies one message. The studio is the rest of the window, for the
    /// document, the monitor and the destination; the pane's own state is
    /// `self`.
    pub fn update(&mut self, msg: FrameMsg, studio: &mut Studio) {
        match msg {
            FrameMsg::Open => {
                if studio.session.is_none() {
                    return;
                }
                self.open = true;
                self.phase = FramePhase::Idle;
                self.message.clear();
                self.written.clear();
                self.written_bytes = 0;
                // The frame being taken is the one showing now: stop the
                // transport and keep its instant, so the picture cannot
                // move out from under the sheet.
                if studio.playing {
                    studio.pause();
                }
                self.at = studio.playhead;
                let stamp = frames_timecode(self.at, studio.frame_rate()).replace(':', ".");
                self.name = format!("frame-{stamp}");
                self.resolution = ExportPane::own_choice(studio);
                self.custom_size = studio.output_size();
                // The project folder, or the Browse pick remembered for it,
                // as Export opens on.
                self.folder = studio
                    .session
                    .as_ref()
                    .map(|session| {
                        studio
                            .prefs
                            .export_folders
                            .get(session.path())
                            .filter(|folder| Path::new(folder.as_str()).is_dir())
                            .cloned()
                            .unwrap_or_else(|| session.path().to_owned())
                    })
                    .unwrap_or_default();
            }
            // Dismissing a sheet that is still rendering would lose the
            // picture with nothing to say; the × is gone while it runs.
            FrameMsg::Close => {
                if self.phase != FramePhase::Running {
                    self.open = false;
                }
            }
            FrameMsg::NameEdited(name) => self.name = name,
            FrameMsg::ResolutionChanged(index) => {
                let ladder = ExportPane::ladder(studio);
                let picked = Resolution::at(index.max(0) as usize, ladder.len());
                if picked == Resolution::Custom {
                    match self.resolution {
                        Resolution::Rung(rung) => {
                            self.custom_size = ExportPane::frame_for(
                                studio,
                                ladder[rung.min(ladder.len() - 1)],
                            );
                        }
                        Resolution::Original => self.custom_size = original_size(studio),
                        Resolution::Custom => {}
                    }
                }
                self.resolution = picked;
            }
            FrameMsg::CustomWidth(width) => {
                self.custom_size = custom_frame(width, self.custom_size.1 as f32);
                self.resolution = Resolution::Custom;
            }
            FrameMsg::CustomHeight(height) => {
                self.custom_size = custom_frame(self.custom_size.0 as f32, height);
                self.resolution = Resolution::Custom;
            }
            FrameMsg::FormatChanged(index) => {
                self.format = FrameFormat::from_index(index).index();
            }
            FrameMsg::QualityChanged(quality) => {
                if quality.is_finite() {
                    self.quality = (quality.round() as i32).clamp(1, 100) as u8;
                }
            }
            FrameMsg::Browse => {
                let title = t("export.exportTo");
                let current = self.folder.clone();
                crate::host::after_dialog(
                    move || platform::pick_folder(&title, &current),
                    |studio, _, _, folder| {
                        studio.handle(Msg::Frame(FrameMsg::FolderChosen(
                            folder.to_string_lossy().into_owned(),
                        )));
                    },
                );
            }
            FrameMsg::FolderChosen(folder) => {
                self.folder = folder;
                if let Some(session) = studio.session.as_ref() {
                    let path = session.path().to_string();
                    studio
                        .prefs
                        .export_folders
                        .insert(path, self.folder.clone());
                    studio.prefs.save(&studio.host.dirs);
                }
            }
            FrameMsg::Reveal => {
                if !self.written.is_empty()
                    && let Err(error) = platform::reveal(&self.written)
                {
                    studio.notify(&tf("export.couldNotShowFile", &[&error]), true);
                }
            }
            FrameMsg::Start => self.begin(studio, false),
            FrameMsg::Overwrite => self.begin(studio, true),
            FrameMsg::Again => {
                self.phase = FramePhase::Idle;
                self.message.clear();
            }
            FrameMsg::Finished(Ok(written)) => {
                self.phase = FramePhase::Done;
                self.written_bytes = std::fs::metadata(&written).map_or(0, |meta| meta.len());
                self.written = written.clone();
                studio.notify(&tf("studio.frameSaved", &[&written]), false);
            }
            FrameMsg::Finished(Err(Halt::Cancelled)) => {
                if self.phase == FramePhase::Running {
                    self.phase = FramePhase::Idle;
                }
            }
            FrameMsg::Finished(Err(Halt::Failed(error))) => {
                self.phase = FramePhase::Failed;
                self.message = error.clone();
                studio.notify(&tf("studio.couldNotSaveFrame", &[&error]), true);
            }
        }
    }

    /// The format picked.
    fn format(&self) -> FrameFormat {
        FrameFormat::from_index(self.format as i32)
    }

    /// The frame the picture is written at: the original video's own size,
    /// the sheet's rung of the ladder along the project's aspect, or the
    /// typed frame on Custom.
    pub fn size(&self, studio: &Studio) -> (u32, u32) {
        match self.resolution {
            Resolution::Original => original_size(studio),
            Resolution::Custom => self.custom_size,
            Resolution::Rung(rung) => {
                let ladder = ExportPane::ladder(studio);
                ExportPane::frame_for(studio, ladder[rung.min(ladder.len().saturating_sub(1))])
            }
        }
    }

    /// Starts the render on a worker, once the name is a file's and no
    /// file is already there; its report comes back as a message.
    fn begin(&mut self, studio: &mut Studio, overwrite: bool) {
        if studio.session.is_none() {
            return;
        }
        if doc_view::items(studio.committed()).is_empty() {
            self.phase = FramePhase::Failed;
            self.message = t("frame.nothingToExtract");
            return;
        }
        let Some(name) = file_name(&self.name) else {
            self.phase = FramePhase::Failed;
            self.message = t("export.nameNeedsToBeAFileName");
            return;
        };
        let format = self.format();
        let output = format!(
            "{}/{name}.{}",
            self.folder.trim_end_matches('/'),
            format.extension()
        );
        if !overwrite && Path::new(&output).exists() {
            studio.confirm = Some(crate::studio::Confirm::ReplaceFrame { path: output });
            return;
        }
        let Some(session) = studio.session.as_ref() else {
            return;
        };
        let project = session.document();
        let project_dir = PathBuf::from(session.path());
        let (width, height) = self.size(studio);
        let frame = showing_frame(studio);
        let color_space = concat_export::ColorSpace::of(&frame.color);
        let canvas = [frame.canvas.r, frame.canvas.g, frame.canvas.b, frame.canvas.a];
        let at = f64::from(self.at);
        let quality = self.quality;
        let titles = Arc::clone(&studio.host.titles);
        let monitor = studio.host.monitor.clone();

        self.phase = FramePhase::Running;
        self.message.clear();
        self.written.clear();
        self.written_bytes = 0;

        spawn_export(
            move || -> Result<String, Halt> {
                // The titles are painted at the picture's own size, as an
                // export paints them: a 4K still of an HD edit is sharp.
                let cancel = std::sync::atomic::AtomicBool::new(false);
                let Some(painted) = titles.clips_unless(&project, width, height, &cancel) else {
                    return Err(Halt::Cancelled);
                };
                let mut clips = match project.view.showing {
                    Some(sequence) => {
                        concat_export::flatten::clips(&project, sequence, Some(&project_dir))
                    }
                    None => Vec::new(),
                };
                clips.extend(painted.into_iter().map(|title| title.clip));
                let clips = Arc::new(clips);
                let spec = FrameSpec {
                    time: at,
                    width,
                    height,
                    moving: false,
                    proxy: false,
                    color_space,
                    canvas,
                    nearest: false,
                };
                let pixels = monitor
                    .frame(clips, &frame, spec)
                    .map_err(Halt::Failed)?;
                let path = PathBuf::from(&output);
                if let Some(parent) = path.parent()
                    && let Err(error) = std::fs::create_dir_all(parent)
                {
                    return Err(Halt::Failed(format!(
                        "could not create {}: {error}",
                        parent.display()
                    )));
                }
                // Written beside the destination and renamed over it at the
                // end, so a failed write never leaves half a picture there.
                let temp = PathBuf::from(format!("{output}.part"));
                if let Err(error) = write_image(&temp, format, &pixels, width, height, quality) {
                    let _ = std::fs::remove_file(&temp);
                    return Err(Halt::Failed(error));
                }
                if path.exists() {
                    let _ = std::fs::remove_file(&path);
                }
                if let Err(error) = std::fs::rename(&temp, &path) {
                    let _ = std::fs::remove_file(&temp);
                    return Err(Halt::Failed(error.to_string()));
                }
                Ok(output)
            },
            |studio, _, _, result| studio.handle(Msg::Frame(FrameMsg::Finished(result))),
        );
    }

    /// The sheet as Slint shows it.
    pub fn data(&self, studio: &Studio) -> FrameData {
        let (width, height) = self.size(studio);
        let format = self.format();
        let frame = showing_frame(studio);
        let formats: Vec<SharedString> = FrameFormat::ALL
            .iter()
            .map(|format| match format {
                FrameFormat::Png => "PNG",
                FrameFormat::Jpeg => "JPEG",
                FrameFormat::Bmp => "BMP",
            })
            .map(SharedString::from)
            .collect();
        let details: Vec<SharedString> = FrameFormat::ALL
            .iter()
            .map(|format| match format {
                FrameFormat::Png => t("frame.formatPng"),
                FrameFormat::Jpeg => tf("frame.formatJpeg", &[&self.quality]),
                FrameFormat::Bmp => t("frame.formatBmp"),
            })
            .map(SharedString::from)
            .collect();
        FrameData {
            open: self.open,
            name: self.name.as_str().into(),
            path: format!(
                "{}/{}.{}",
                self.folder.trim_end_matches('/'),
                self.name.trim(),
                format.extension()
            )
            .into(),
            timecode: frames_timecode(self.at, studio.frame_rate()).into(),
            size: format!("{width} × {height}").into(),
            format: format.index() as i32,
            formats: ModelRc::new(VecModel::from(formats)),
            format_details: ModelRc::new(VecModel::from(details)),
            resolution: self.resolution.index(ExportPane::ladder(studio).len()) as i32,
            resolutions: {
                let mut sizes: Vec<SharedString> = vec![t("export.originalResolution").into()];
                sizes.extend(ExportPane::ladder(studio).iter().map(|rung| {
                    let (width, height) = ExportPane::frame_for(studio, *rung);
                    format!("{width} × {height}").into()
                }));
                sizes.push(t("common.custom").into());
                ModelRc::new(VecModel::from(sizes))
            },
            custom_resolution: self.resolution == Resolution::Custom,
            custom_width: self.custom_size.0 as f32,
            custom_height: self.custom_size.1 as f32,
            quality: f32::from(self.quality),
            lossy: format.lossy(),
            see_through: frame.canvas.a < 255,
            keeps_alpha: format.keeps_alpha(),
            phase: self.phase,
            message: self.message.as_str().into(),
            written: self.written.as_str().into(),
            done_size: bytes(self.written_bytes as f32).into(),
            empty: doc_view::items(studio.committed()).is_empty(),
        }
    }
}

/// Writes `pixels` (`width` × `height`, RGBA) to `path` in `format`.
fn write_image(
    path: &Path,
    format: FrameFormat,
    pixels: &[u8],
    width: u32,
    height: u32,
    quality: u8,
) -> Result<(), String> {
    use std::io::Write;

    let file = std::fs::File::create(path).map_err(|error| error.to_string())?;
    let mut writer = std::io::BufWriter::new(file);
    match format {
        FrameFormat::Png => {
            use image::ImageEncoder;
            let encoder = image::codecs::png::PngEncoder::new(&mut writer);
            encoder
                .write_image(
                    pixels,
                    width,
                    height,
                    image::ExtendedColorType::Rgba8,
                )
                .map_err(|error| error.to_string())?;
        }
        FrameFormat::Jpeg => {
            let rgb = rgb_on_black(pixels);
            let mut encoder =
                image::codecs::jpeg::JpegEncoder::new_with_quality(&mut writer, quality);
            encoder
                .encode(&rgb, width, height, image::ColorType::Rgb8.into())
                .map_err(|error| error.to_string())?;
        }
        FrameFormat::Bmp => {
            let rgb = rgb_on_black(pixels);
            write_bmp(&mut writer, &rgb, width, height).map_err(|error| error.to_string())?;
        }
    }
    writer.flush().map_err(|error| error.to_string())?;
    Ok(())
}

/// RGBA as RGB over black: the clear parts of a transparent canvas come out
/// black in a format that keeps no alpha.
fn rgb_on_black(rgba: &[u8]) -> Vec<u8> {
    let mut rgb = Vec::with_capacity(rgba.len() / 4 * 3);
    for pixel in rgba.chunks_exact(4) {
        let alpha = u32::from(pixel[3]);
        for channel in &pixel[..3] {
            rgb.push(((u32::from(*channel) * alpha + 127) / 255) as u8);
        }
    }
    rgb
}

/// Writes a 24-bit BMP, bottom-up with rows padded to four bytes.
fn write_bmp(
    writer: &mut impl std::io::Write,
    rgb: &[u8],
    width: u32,
    height: u32,
) -> std::io::Result<()> {
    let row = (width as usize * 3 + 3) & !3;
    let image_size = row * height as usize;
    let file_size = 54 + image_size;

    writer.write_all(b"BM")?;
    writer.write_all(&(file_size as u32).to_le_bytes())?;
    writer.write_all(&[0u8; 4])?;
    writer.write_all(&54u32.to_le_bytes())?;
    // BITMAPINFOHEADER
    writer.write_all(&40u32.to_le_bytes())?;
    writer.write_all(&(width as i32).to_le_bytes())?;
    writer.write_all(&(height as i32).to_le_bytes())?;
    writer.write_all(&1u16.to_le_bytes())?;
    writer.write_all(&24u16.to_le_bytes())?;
    writer.write_all(&0u32.to_le_bytes())?;
    writer.write_all(&(image_size as u32).to_le_bytes())?;
    writer.write_all(&2835i32.to_le_bytes())?;
    writer.write_all(&2835i32.to_le_bytes())?;
    writer.write_all(&0u32.to_le_bytes())?;
    writer.write_all(&0u32.to_le_bytes())?;

    let mut line = vec![0u8; row];
    for y in (0..height as usize).rev() {
        let start = y * width as usize * 3;
        let source = &rgb[start..start + width as usize * 3];
        for x in 0..width as usize {
            line[x * 3] = source[x * 3 + 2];
            line[x * 3 + 1] = source[x * 3 + 1];
            line[x * 3 + 2] = source[x * 3];
        }
        for padding in &mut line[width as usize * 3..] {
            *padding = 0;
        }
        writer.write_all(&line)?;
    }
    Ok(())
}
