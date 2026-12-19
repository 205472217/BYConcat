// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

//! The batch-split sheet: many files out of the original videos on the
//! lanes.
//!
//! Export renders one file from the whole composited timeline. This writes
//! one file per stretch of original footage, handing the engine a clip
//! list of bare source cuts: no effects, titles, transitions, animation,
//! masks, blend modes or other lanes. The mode picker names three ways of
//! grouping those stretches; [`BatchSplitMode::SplitFirstTrack`] is the
//! one built so far, and [`segments`] is the one place a later mode needs
//! a branch - everything downstream (naming, the overwrite question, the
//! resolution, the requests, the worker) already works on a list of
//! [`Segment`]s.

use std::path::Path;

use concat_core::Halt;
use concat_doc::model::{Content, Item, MediaKind, Model, Take};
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

/// How the stretches of original video are grouped into files.
///
/// The picker shows all three so the shape of the feature is visible; the
/// last two are not pickable yet (see [`BatchSplitMode::built`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchSplitMode {
    /// One file per item on the first (main) lane: the stretches between
    /// its split points.
    SplitFirstTrack,
    /// One file per item on every lane.
    SplitAllTracks,
    /// One file per lane, every item on it joined in time order.
    ByTrack,
}

impl BatchSplitMode {
    /// Every mode, in the dropdown's order.
    const ALL: [Self; 3] = [Self::SplitFirstTrack, Self::SplitAllTracks, Self::ByTrack];

    fn from_index(index: i32) -> Self {
        Self::ALL[(index.max(0) as usize).min(Self::ALL.len() - 1)]
    }

    fn index(self) -> usize {
        Self::ALL.iter().position(|mode| *mode == self).unwrap_or(0)
    }

    /// Whether the mode writes files yet.
    fn built(self) -> bool {
        matches!(self, Self::SplitFirstTrack)
    }

}

/// One output file: its name, and the bare source cuts that make it.
struct Segment {
    /// The part of the file name after the project's name, e.g. `"01"`.
    name: String,
    clips: Vec<ExportClip>,
}

/// The stretches the picked mode writes, in file order.
///
/// Lanes are bottom-most first, and the first one is where a placement
/// with no lane named lands (`first_free` in concat-doc's `place`). It is
/// the main track, so it is the "first track" the mode reads. Every other
/// mode is a different fold over the same `lanes` and their items, which
/// is why they belong here rather than in three places downstream.
fn segments(studio: &Studio, mode: BatchSplitMode) -> Vec<Segment> {
    let doc = studio.doc();
    let lanes = doc_view::lanes(doc);
    match mode {
        BatchSplitMode::SplitFirstTrack => {
            let Some(lane) = lanes.first() else {
                return Vec::new();
            };
            doc_view::on_lane(doc, *lane)
                .filter_map(|(_, item)| original_clip(doc, item, 0.0))
                .enumerate()
                .map(|(index, clip)| Segment {
                    name: format!("{:02}", index + 1),
                    clips: vec![clip],
                })
                .collect()
        }
        // Planned: every lane's items, or one segment per lane with its
        // clips laid at their timeline starts. Both fold the same
        // `original_clip` over `doc_view::lanes`; nothing else changes.
        BatchSplitMode::SplitAllTracks | BatchSplitMode::ByTrack => Vec::new(),
    }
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

/// Everything that can happen to the batch-split sheet.
#[derive(Clone, Debug)]
pub enum BatchSplitMsg {
    /// The title strip's button.
    Open,
    Close,
    ModeChanged(i32),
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

/// The batch-split sheet's state.
pub struct BatchSplitPane {
    pub open: bool,
    pub mode: BatchSplitMode,
    /// The resolution picked: the original video's own (each segment at its
    /// own source's size), a rung of the ladder, or the typed frame.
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
            mode: BatchSplitMode::SplitFirstTrack,
            // Splitting writes each stretch of original footage at its own
            // source's size unless the sheet is told otherwise: the split
            // does no more to the picture than cutting the file would.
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
                // Every split opens on the original footage's own sizes:
                // each file is written at its source's resolution with
                // nothing scaled, unless another row is picked.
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
            // A mode not built yet is never pickable in the sheet; refuse
            // it here too, so a stray index cannot start an empty run.
            BatchSplitMsg::ModeChanged(index) => {
                let mode = BatchSplitMode::from_index(index);
                if mode.built() {
                    self.mode = mode;
                }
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
                        Resolution::Original => self.custom_size = original_size(studio),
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
    /// the same bounds as Export and the new-project sheet. On Original,
    /// each segment's own source decides; see [`Self::segment_size`].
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

    /// The frame one segment's file is written at: on Original, its own
    /// source video's own pixels, so the file is written at the original
    /// resolution with nothing scaled; otherwise the frame the sheet has
    /// picked.
    fn segment_size(&self, studio: &Studio, part: &Segment) -> (u32, u32) {
        if self.resolution == Resolution::Original
            && let Some((width, height)) = part
                .clips
                .first()
                .and_then(|clip| clip.media_width.zip(clip.media_height))
        {
            return even_frame(width, height);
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
        if !self.mode.built() {
            self.phase = BatchSplitPhase::Failed;
            self.message = t("batchSplit.modeNotReady");
            return;
        }
        let parts = segments(studio, self.mode);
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
        let parts = segments(studio, self.mode);
        let count = parts.len();
        let mut resolutions: Vec<SharedString> =
            vec![t("export.originalResolution").into()];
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
            mode: self.mode.index() as i32,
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

    /// The picker's three modes keep their order, and only the first is
    /// built: adding a mode is one branch in `segments` and one `built`.
    #[test]
    fn modes_are_stable_and_only_one_is_built() {
        assert_eq!(BatchSplitMode::from_index(0), BatchSplitMode::SplitFirstTrack);
        assert_eq!(BatchSplitMode::from_index(1), BatchSplitMode::SplitAllTracks);
        assert_eq!(BatchSplitMode::from_index(2), BatchSplitMode::ByTrack);
        assert_eq!(BatchSplitMode::from_index(99), BatchSplitMode::ByTrack);
        assert_eq!(BatchSplitMode::from_index(-1), BatchSplitMode::SplitFirstTrack);
        assert!(BatchSplitMode::SplitFirstTrack.built());
        assert!(!BatchSplitMode::SplitAllTracks.built());
        assert!(!BatchSplitMode::ByTrack.built());
        for (index, mode) in BatchSplitMode::ALL.iter().enumerate() {
            assert_eq!(mode.index(), index);
        }
    }

    #[test]
    fn folder_label_is_just_the_last_name() {
        assert_eq!(folder_label("C:/Users/me/Movies"), "Movies");
        assert_eq!(folder_label("/tmp/clips/"), "clips");
        assert_eq!(folder_label(""), "");
    }
}
