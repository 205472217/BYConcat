// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

//! The batch-export sheet: many files out of the original videos on the
//! lanes.
//!
//! Export renders one file from the whole composited timeline. This writes
//! files out of the individual tracks, handing the engine a clip list of
//! bare source cuts: no effects, titles, transitions, animation, masks,
//! blend modes or other tracks. Two pickers shape the run: the track
//! (every track, or one of them by the number the timeline headers show)
//! and the method (one file per clip, or one file per track with its clips
//! joined in time order). [`segments`] is the one place either choice is
//! read; everything downstream (naming, the overwrite question, the
//! resolution, the requests, the worker) already works on a list of
//! [`Segment`]s.

use std::path::Path;

use concat_core::Halt;
use concat_doc::model::{Content, Item, LaneId, MediaKind, Model, Take};
use concat_export::{ClipKind, ColorSpace, ExportClip, ExportRequest};
use concat_host::export;
use concat_media::{ColorRange, RateMode, VideoCodec};
use slint::{ModelRc, SharedString, VecModel};

use crate::doc_view;
use crate::host::{on_ui, spawn_export};
use crate::i18n::{t, tf};
use crate::panes::export::{
    ExportPane, Resolution, even_frame, file_name, original_size, recommended_kbps,
};
use crate::panes::Msg;
use crate::platform;
use crate::studio::{EXPORT_CRF, Studio, custom_frame, home_folder};
use crate::ui::{BatchSplitData, BatchSplitPhase};

/// How the stretches of original video on the picked track(s) are grouped
/// into files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchSplitStyle {
    /// One file per clip on the track: each stretch of original footage is
    /// a file of its own.
    Segments,
    /// One file per track: its clips joined back to back in time order.
    Merged,
}

impl BatchSplitStyle {
    /// Every style, in the dropdown's order.
    const ALL: [Self; 2] = [Self::Segments, Self::Merged];

    fn from_index(index: i32) -> Self {
        Self::ALL[(index.max(0) as usize).min(Self::ALL.len() - 1)]
    }

    fn index(self) -> usize {
        Self::ALL.iter().position(|style| *style == self).unwrap_or(0)
    }
}

/// One output file: its name, the bare source cuts that make it, and the
/// frame "Default" writes it at.
struct Segment {
    /// The part of the file name after the project's name, e.g. `"01"` or
    /// `"2_03"` when the run covers several tracks alike.
    name: String,
    clips: Vec<ExportClip>,
    /// The track's first clip's own pixels, even on both sides: what the
    /// resolution picker's Default row writes every file of that track at,
    /// whether the track is split or merged.
    default_size: (u32, u32),
}

/// The lanes in the order the timeline shows them: top row first. That is
/// the order the headers number 轨道1, 轨道2, ... from the top down, and
/// the order the sheet's track picker lists; the document keeps its lanes
/// bottom first, so the top row is its last lane.
fn display_lanes(doc: &Model) -> Vec<LaneId> {
    let mut lanes = doc_view::lanes(doc);
    lanes.reverse();
    lanes
}

/// The files the picked track(s) and method write, in file order.
///
/// `track` is the track picker's row: 0 for every track, otherwise the
/// 1-based number the headers label (1 is the top row). With more than one
/// track in the run every split file's name carries its track number, so
/// files from different tracks never land on each other; a merged file
/// always carries it, one file per track.
fn segments(studio: &Studio, track: usize, style: BatchSplitStyle) -> Vec<Segment> {
    let doc = studio.doc();
    let lanes = display_lanes(doc);
    let picked: Vec<(usize, LaneId)> = if track == 0 {
        lanes
            .iter()
            .enumerate()
            .map(|(index, lane)| (index + 1, *lane))
            .collect()
    } else {
        lanes
            .get(track - 1)
            .map(|lane| vec![(track, *lane)])
            .unwrap_or_default()
    };
    let multi = picked.len() > 1;
    let mut out = Vec::new();
    for (number, lane) in picked {
        let mut items: Vec<&Item> = doc_view::on_lane(doc, lane).map(|(_, item)| item).collect();
        items.sort_by(|a, b| doc_view::start_s(a).total_cmp(&doc_view::start_s(b)));
        let mut cuts: Vec<ExportClip> = Vec::new();
        for item in items {
            if let Some(clip) = original_clip(doc, item, 0.0) {
                cuts.push(clip);
            }
        }
        if cuts.is_empty() {
            continue;
        }
        // Default resolution: the track's first clip's own pixels. Every
        // file this track writes - split or merged - takes that frame, and
        // each track is read on its own.
        let default_size = cuts
            .iter()
            .find_map(|clip| clip.media_width.zip(clip.media_height))
            .map(|(width, height)| even_frame(width, height))
            .unwrap_or_else(|| {
                let (width, height) = studio.output_size();
                even_frame(width, height)
            });
        match style {
            BatchSplitStyle::Segments => {
                for (index, clip) in cuts.into_iter().enumerate() {
                    let name = if multi {
                        format!("{number}_{:02}", index + 1)
                    } else {
                        format!("{:02}", index + 1)
                    };
                    out.push(Segment {
                        name,
                        clips: vec![clip],
                        default_size,
                    });
                }
            }
            BatchSplitStyle::Merged => {
                // Joined back to back: the clips keep their track order and
                // lose the gaps between them.
                let mut start = 0.0;
                for clip in &mut cuts {
                    clip.start = start;
                    start += clip.duration;
                }
                out.push(Segment {
                    name: format!("{number}"),
                    clips: cuts,
                    default_size,
                });
            }
        }
    }
    out
}

/// One item as a bare cut of the file it was made from, or `None` for
/// anything that is not an original moving picture.
///
/// Everything a full export would add - effects, transitions, keys,
/// masks, crop, speed curves, animation, an enhanced copy - is left at
/// `ExportClip::blank`'s defaults. Only the fields that name the source
/// and the stretch of it the item shows are set, so the engine reads the
/// original video and nothing else. The `TimeMap`'s pace is kept: it maps
/// the item's content time to the file's own time, and dropping it would
/// read the wrong stretch of a clip played at another speed.
fn original_clip(doc: &Model, item: &Item, start: f64) -> Option<ExportClip> {
    let Content::Media(cut) = &item.content else {
        return None;
    };
    let media = doc.media.get(cut.media)?;
    if media.kind != MediaKind::Video || cut.take != Take::Whole || media.placeholder {
        return None;
    }
    let mut clip = ExportClip::blank(ClipKind::Video, start, doc_view::len_s(item), 0);
    clip.path = media.path.clone();
    clip.audio_stream = cut.stream;
    clip.color_range = media
        .range
        .as_ref()
        .and_then(concat_export::engine_range);
    clip.source_start = cut
        .time
        .source_of(item.offset)
        .map_or(0.0, doc_view::secs)
        .max(0.0);
    clip.speed = cut.time.pace_at(item.offset).unwrap_or(1.0).abs();
    clip.has_audio = Some(media.has_sound);
    clip.media_width = media.size.map(|size| size.width.get());
    clip.media_height = media.size.map(|size| size.height.get());
    clip.media_duration = media.length.map(doc_view::len_secs);
    Some(clip)
}

/// Everything that can happen to the batch-export sheet.
#[derive(Clone, Debug)]
pub enum BatchSplitMsg {
    /// The title strip's button.
    Open,
    Close,
    /// The track picker's row: 0 for every track, otherwise the 1-based
    /// number the timeline headers label.
    TrackChanged(i32),
    /// The method picker's row: 0 for one file per clip, 1 for one file per
    /// track.
    StyleChanged(i32),
    /// A rung of the export resolution ladder, or one past its end for
    /// the typed frame.
    ResolutionChanged(i32),
    CustomWidth(f32),
    CustomHeight(f32),
    /// Pick the folder the files go in.
    Browse,
    FolderChosen(String),
    Start,
    /// The overwrite sheet's answer.
    Overwrite,
    Cancel,
    Again,
    /// Show the folder holding the written files.
    Reveal,
    /// The worker's place across every file, `0..=1`.
    Progress {
        fraction: f32,
        stage: String,
    },
    /// The worker is done: the files written, or why not.
    Finished(Result<Vec<String>, Halt>),
}

/// The batch-export sheet's state.
pub struct BatchSplitPane {
    pub open: bool,
    /// The track picker's row: 0 for every track, otherwise the 1-based
    /// number the headers label (1 is the top row).
    pub track: usize,
    pub style: BatchSplitStyle,
    /// The resolution picked: the default (each track's first clip's own
    /// pixels, taken per track), a rung of the ladder, or the typed frame.
    pub resolution: Resolution,
    /// The typed frame, even on both sides, within the new project's bounds.
    pub custom_size: (u32, u32),
    pub folder: String,
    pub phase: BatchSplitPhase,
    pub progress: f32,
    pub stage: String,
    pub message: String,
    /// The files the last run wrote, for Reveal.
    written: Vec<String>,
}

impl Default for BatchSplitPane {
    fn default() -> Self {
        Self {
            open: false,
            track: 0,
            style: BatchSplitStyle::Segments,
            // Exports at each track's first clip's own size unless the sheet
            // is told otherwise: the export does no more to the picture than
            // cutting the file would.
            resolution: Resolution::Original,
            custom_size: (1920, 1080),
            folder: home_folder("Movies"),
            phase: BatchSplitPhase::Idle,
            progress: 0.0,
            stage: String::new(),
            message: String::new(),
            written: Vec::new(),
        }
    }
}

impl BatchSplitPane {
    /// Applies one message. The studio is the rest of the window, for the
    /// document and the job slot; the pane's own state is `self`.
    pub fn update(&mut self, msg: BatchSplitMsg, studio: &mut Studio) {
        match msg {
            BatchSplitMsg::Open => {
                self.open = true;
                self.phase = BatchSplitPhase::Idle;
                self.message.clear();
                // Every opening starts on every track: a track picked last
                // time may have been deleted since, and its number now
                // names a different row (or none) than the one chosen.
                self.track = 0;
                // Every export opens on Default: each track's first clip's
                // own size, with nothing scaled, unless another row is
                // picked.
                self.resolution = Resolution::Original;
                self.custom_size = studio.output_size();
                // The project folder, or the Browse pick remembered for it,
                // as Export opens on (#750 / #836).
                self.folder = studio
                    .session
                    .as_ref()
                    .and_then(|session| studio.prefs.export_folders.get(session.path()).cloned())
                    .unwrap_or_else(|| home_folder("Movies"));
            }
            BatchSplitMsg::Close => self.open = false,
            BatchSplitMsg::TrackChanged(index) => {
                self.track = index.max(0) as usize;
            }
            BatchSplitMsg::StyleChanged(index) => {
                self.style = BatchSplitStyle::from_index(index);
            }
            BatchSplitMsg::ResolutionChanged(index) => {
                let ladder = ExportPane::ladder(studio);
                let picked = Resolution::at(index.max(0) as usize, ladder.len());
                // Switching to Custom starts from the frame that was
                // showing, so the size under the person's feet never
                // changes by picking it.
                if picked == Resolution::Custom {
                    match self.resolution {
                        Resolution::Rung(rung) => {
                            self.custom_size = ExportPane::frame_for(
                                studio,
                                ladder[rung.min(ladder.len() - 1)],
                            );
                        }
                        Resolution::Original => {
                            self.custom_size = self.default_size(studio);
                        }
                        Resolution::Custom => {}
                    }
                }
                self.resolution = picked;
            }
            BatchSplitMsg::CustomWidth(width) => {
                self.custom_size = custom_frame(width, self.custom_size.1 as f32);
                self.resolution = Resolution::Custom;
            }
            BatchSplitMsg::CustomHeight(height) => {
                self.custom_size = custom_frame(self.custom_size.0 as f32, height);
                self.resolution = Resolution::Custom;
            }
            BatchSplitMsg::Browse => {
                let title = t("export.exportTo");
                let current = self.folder.clone();
                crate::host::after_dialog(
                    move || platform::pick_folder(&title, &current),
                    |studio, _, _, folder| {
                        studio.handle(Msg::BatchSplit(BatchSplitMsg::FolderChosen(
                            folder.to_string_lossy().into_owned(),
                        )));
                    },
                );
            }
            BatchSplitMsg::FolderChosen(folder) => {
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
            BatchSplitMsg::Reveal => {
                let where_to = self
                    .written
                    .first()
                    .cloned()
                    .unwrap_or_else(|| self.folder.clone());
                if let Err(error) = platform::reveal(&where_to) {
                    studio.notify(&tf("export.couldNotShowFile", &[&error]), true);
                }
            }
            BatchSplitMsg::Start => self.begin(studio, false),
            BatchSplitMsg::Overwrite => self.begin(studio, true),
            BatchSplitMsg::Cancel => {
                studio.host.exporter.cancel();
                self.phase = BatchSplitPhase::Idle;
                self.progress = 0.0;
            }
            BatchSplitMsg::Again => {
                self.phase = BatchSplitPhase::Idle;
                self.progress = 0.0;
                self.message.clear();
            }
            BatchSplitMsg::Progress { fraction, stage } => {
                if self.phase == BatchSplitPhase::Running {
                    self.progress = fraction.clamp(0.0, 1.0);
                    self.stage = stage;
                }
            }
            BatchSplitMsg::Finished(Ok(written)) => {
                self.phase = BatchSplitPhase::Done;
                self.progress = 1.0;
                self.written = written;
                studio.notify(&t("batchSplit.finished"), false);
            }
            BatchSplitMsg::Finished(Err(Halt::Cancelled)) => {
                if self.phase == BatchSplitPhase::Running {
                    self.phase = BatchSplitPhase::Idle;
                    self.progress = 0.0;
                }
            }
            BatchSplitMsg::Finished(Err(Halt::Failed(error))) => {
                self.phase = BatchSplitPhase::Failed;
                self.message = error.clone();
                studio.notify(&tf("batchSplit.failed", &[&error]), true);
            }
        }
    }

    /// The frame the files are written at: a rung of the ladder along the
    /// project's aspect, or the typed frame on Custom. The same ladder and
    /// the same bounds as Export and the new-project sheet. On Original
    /// (the picker's Default), each track's first clip decides; see
    /// [`Self::segment_size`].
    fn size(&self, studio: &Studio) -> (u32, u32) {
        match self.resolution {
            Resolution::Original => original_size(studio),
            Resolution::Custom => self.custom_size,
            Resolution::Rung(rung) => {
                let ladder = ExportPane::ladder(studio);
                ExportPane::frame_for(studio, ladder[rung.min(ladder.len().saturating_sub(1))])
            }
        }
    }

    /// The track picker's row as it is drawn, with a track number past the
    /// stack (a track removed while the sheet sat open) falling back to
    /// every track, as the picker shows it.
    fn track(&self, studio: &Studio) -> usize {
        if self.track <= display_lanes(studio.doc()).len() {
            self.track
        } else {
            0
        }
    }

    /// The frame Default writes the picked tracks at: the first picked
    /// track's first clip's own pixels, or the project's own size when
    /// there is nothing to read.
    fn default_size(&self, studio: &Studio) -> (u32, u32) {
        segments(studio, self.track(studio), self.style)
            .first()
            .map(|part| part.default_size)
            .unwrap_or_else(|| original_size(studio))
    }

    /// The frame one segment's file is written at: on Original (Default),
    /// its track's first clip's own pixels, so every file the track writes
    /// - split or merged - is that one frame and nothing is scaled;
    /// otherwise the frame the sheet has picked.
    fn segment_size(&self, studio: &Studio, part: &Segment) -> (u32, u32) {
        if self.resolution == Resolution::Original {
            return part.default_size;
        }
        self.size(studio)
    }

    /// Begins the run: names the files, asks before replacing any, then
    /// starts one export job that renders the requests in order.
    fn begin(&mut self, studio: &mut Studio, overwrite: bool) {
        if studio.session.is_none() {
            self.phase = BatchSplitPhase::Failed;
            self.message = t("batchSplit.noProject");
            return;
        }
        let parts = segments(studio, self.track(studio), self.style);
        if parts.is_empty() {
            self.phase = BatchSplitPhase::Failed;
            self.message = t("batchSplit.nothingToExport");
            return;
        }
        let stem = file_name(&studio.project_name).unwrap_or_else(|| "segment".to_owned());
        let folder = self.folder.trim_end_matches('/');
        let container = VideoCodec::H264.container();
        let outputs: Vec<String> = parts
            .iter()
            .map(|part| format!("{folder}/{stem}_{}.{container}", part.name))
            .collect();
        if !overwrite
            && let Some(first) = outputs
                .iter()
                .find(|path| Path::new(path).exists())
                .cloned()
        {
            studio.confirm = Some(crate::studio::Confirm::ReplaceBatchSplit {
                paths: outputs,
                first,
            });
            return;
        }

        let rate = doc_view::frame_rate(studio.doc());
        let (num, den) = (i64::from(rate.num()), i64::from(rate.den()));
        let fps = num as f32 / den.max(1) as f32;
        let requests: Vec<ExportRequest> = parts
            .iter()
            .zip(outputs.iter())
            .map(|(part, output)| {
                let (width, height) = self.segment_size(studio, part);
                let bitrate = recommended_kbps((width, height), fps, 1.0, None);
                ExportRequest {
                    output: output.clone(),
                    width,
                    height,
                    rate_num: num,
                    rate_den: den,
                    crf: EXPORT_CRF,
                    preset: "veryfast".into(),
                    codec: VideoCodec::H264,
                    ten_bit: false,
                    rate_mode: RateMode::Average,
                    bitrate_kbps: bitrate,
                    color_range: ColorRange::Limited,
                    color_space: ColorSpace::Sdr,
                    hdr: false,
                    canvas: [0, 0, 0, 255],
                    clips: part.clips.clone(),
                    effect_time_offset: 0.0,
                    resume: None,
                }
            })
            .collect();

        let job = match studio.host.exporter.begin() {
            Ok(job) => job,
            Err(error) => {
                self.phase = BatchSplitPhase::Failed;
                self.message = error;
                return;
            }
        };
        let cancel = job.cancel_handle();
        // The monitor's device, as Export's own render uses: a sibling of
        // its compositor rather than a second device opened through the
        // drivers for the files alone.
        let monitor = studio.host.monitor.clone();

        studio.pause();
        self.phase = BatchSplitPhase::Running;
        self.progress = 0.0;
        self.stage = t("export.preparing");
        self.message.clear();
        self.written.clear();

        spawn_export(
            move || {
                let _job = job;
                let total = requests.len();
                let mut written = Vec::with_capacity(total);
                for (index, request) in requests.iter().enumerate() {
                    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                        return Err(Halt::Cancelled);
                    }
                    let base = index as f32 / total as f32;
                    let share = 1.0 / total as f32;
                    let mut report = |progress: export::Progress| {
                        let within = if progress.total > 0 {
                            progress.frame as f32 / progress.total as f32
                        } else {
                            0.0
                        };
                        let fraction = base + share * within.clamp(0.0, 1.0);
                        let stage = match progress.stage {
                            "rendering" => t("export.renderingVideo"),
                            concat_export::RENDERING_IN_SOFTWARE => t("export.renderingInSoftware"),
                            "mixing audio" => t("export.mixingAudio"),
                            "muxing" => t("export.finalisingFile"),
                            other => other.to_owned(),
                        };
                        on_ui(move |studio, _, _| {
                            studio.handle(Msg::BatchSplit(BatchSplitMsg::Progress {
                                fraction,
                                stage,
                            }));
                        });
                    };
                    let compositor = monitor.off_thread();
                    let path = export::run_on(request, compositor, cancel.as_ref(), &mut report)?;
                    written.push(path);
                }
                Ok(written)
            },
            |studio, _, _, result| studio.handle(Msg::BatchSplit(BatchSplitMsg::Finished(result))),
        );
    }

    /// The sheet as Slint shows it.
    pub fn data(&self, studio: &Studio) -> BatchSplitData {
        let ladder = ExportPane::ladder(studio);
        let track_count = display_lanes(studio.doc()).len();
        let track = self.track(studio);
        let parts = segments(studio, track, self.style);
        let count = parts.len();
        let mut tracks: Vec<SharedString> = vec![t("batchSplit.trackAll").into()];
        tracks.extend(
            (1..=track_count).map(|number| tf("common.trackName", &[&number]).into()),
        );
        let mut resolutions: Vec<SharedString> =
            vec![t("batchSplit.defaultResolution").into()];
        resolutions.extend(ladder.iter().map(|rung| {
            let (width, height) = ExportPane::frame_for(studio, *rung);
            format!("{width} × {height}").into()
        }));
        resolutions.push(t("common.custom").into());
        // What the summary says the files are written at: the one size, or
        // on Original the sizes of the segments' own sources.
        let size_label = if self.resolution == Resolution::Original && count > 0 {
            let mut seen: Vec<(u32, u32)> = Vec::new();
            for part in &parts {
                let size = self.segment_size(studio, part);
                if !seen.contains(&size) {
                    seen.push(size);
                }
            }
            seen.iter()
                .map(|(width, height)| format!("{width} × {height}"))
                .collect::<Vec<_>>()
                .join(" / ")
        } else {
            let (width, height) = self.size(studio);
            format!("{width} × {height}")
        };
        BatchSplitData {
            open: self.open,
            track: track as i32,
            tracks: ModelRc::new(VecModel::from(tracks)),
            style: self.style.index() as i32,
            resolution: self.resolution.index(ladder.len()) as i32,
            resolutions: ModelRc::new(VecModel::from(resolutions)),
            custom_resolution: self.resolution == Resolution::Custom,
            custom_width: self.custom_size.0 as f32,
            custom_height: self.custom_size.1 as f32,
            folder: self.folder.as_str().into(),
            summary: if count == 0 {
                t("batchSplit.noFiles").into()
            } else {
                tf(
                    "batchSplit.summary",
                    &[&count, &size_label, &folder_label(&self.folder)],
                )
                .into()
            },
            count: count as i32,
            phase: self.phase,
            progress: self.progress,
            stage: self.stage.as_str().into(),
            message: self.message.as_str().into(),
            done_count: self.written.len() as i32,
            empty: count == 0,
        }
    }
}

/// The folder's name alone, for the destination line.
fn folder_label(folder: &str) -> String {
    Path::new(folder)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| folder.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The method picker's two rows keep their order: adding one is one
    /// branch in `segments` and one entry in `ALL`.
    #[test]
    fn styles_are_stable() {
        assert_eq!(BatchSplitStyle::from_index(0), BatchSplitStyle::Segments);
        assert_eq!(BatchSplitStyle::from_index(1), BatchSplitStyle::Merged);
        assert_eq!(BatchSplitStyle::from_index(99), BatchSplitStyle::Merged);
        assert_eq!(BatchSplitStyle::from_index(-1), BatchSplitStyle::Segments);
        for (index, style) in BatchSplitStyle::ALL.iter().enumerate() {
            assert_eq!(style.index(), index);
        }
    }

    #[test]
    fn folder_label_is_just_the_last_name() {
        assert_eq!(folder_label("C:/Users/me/Movies"), "Movies");
        assert_eq!(folder_label("/tmp/clips/"), "clips");
        assert_eq!(folder_label(""), "");
    }
}
