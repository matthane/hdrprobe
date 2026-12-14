//! Aggregation of per-RPU Dolby Vision metadata into title-stable levels.
//!
//! Respects the project rule: union of present static levels, distinct L5
//! active areas, set of L2/L8 trim *targets*. We deliberately drop L1 and the
//! per-shot trim *values*.

use std::collections::{BTreeMap, BTreeSet};
use std::hash::{Hash, Hasher};

use bitvec_helpers::bitstream_io_writer::BitstreamIoWriter;
use dolby_vision::rpu::dovi_rpu::DoviRpu;
use dolby_vision::rpu::extension_metadata::blocks::ExtMetadataBlock;
use dolby_vision::rpu::rpu_data_nlq::DoviELType;
use dolby_vision::rpu::vdr_dm_data::VdrDmData;

use crate::container::DvConfig;
use crate::dv::ccid;
use crate::model::{
    ActiveArea, ColorSource, CompatSource, Coverage, DolbyVision, DvCensus,
    FelBrightnessExpansion, L11, L6, LevelPresence, LevelSource, MasteringDisplay,
    MasteringPrimariesMismatch, MetadataCadence, MixedRpu, TrimTarget,
};

/// Metadata levels we census, in report order.
const CENSUS_LEVELS: &[u8] = &[1, 2, 3, 4, 5, 6, 8, 9, 10, 11, 254];

/// Levels folded into [`dm_fingerprint`]: every block-bearing level libdovi
/// models except L4. The title-constant levels (6/9/10/11/254) are included on
/// purpose — they serialize identically on every frame, so they cost a few
/// bytes and spare a judgment call about which levels count as "dynamic". L4
/// is excluded because its temporal-filtering anchors are a per-frame running
/// average by mechanism, present even in shot-based authoring (corpus-verified
/// via dovi_tool export on the P7 FEL CM v2.9 clip: adjacent same-shot frames
/// differ *only* in L4, while the clip's own CM XML is per-shot) — including
/// it would misread every L4-carrying title as per-frame.
const FINGERPRINT_LEVELS: &[u8] = &[1, 2, 3, 5, 6, 8, 9, 10, 11, 254, 255];

#[derive(Default)]
pub struct DvAggregate {
    /// Distinct RPU profile numbers (libdovi's reading of each RPU), in order
    /// of first appearance. The first is the historical first-wins value; more
    /// than one is a title spliced from differently profiled pieces, reported
    /// as found (`dolby_vision.mixed`) the way dovi_tool's summary lists
    /// "Profiles: 5, 8".
    rpu_profiles: Vec<u8>,
    el_type: Option<DoviELType>,
    /// The RPU header's `vdr_bit_depth` (the composer's reconstructed-signal
    /// depth), from the first RPU whose header carried the sequence-info block.
    /// Every parsed RPU passed libdovi's header validation (BL/EL exactly
    /// 10-bit, vdr <= 14), so the value is bounded; whether it *renders* is
    /// decided at finalize (FEL only).
    vdr_bit_depth: Option<u8>,
    rpu_count: usize,
    /// RPUs whose DM data carried the L254 block (the CM v4.0 marker) and
    /// RPUs whose DM data did not (CM v2.9), over every RPU folded. Both
    /// nonzero is a title assembled from differently authored pieces: no
    /// production changes CM version mid-title, so the mix is reported as
    /// found rather than resolved to either side.
    cm_v40_rpus: usize,
    cm_v29_rpus: usize,
    /// L254 dm_version_index (CM v4.0 sub-version), from the first RPU carrying it.
    dm_version_index: Option<u8>,
    /// Distinct L5 offset rectangles (left, right, top, bottom).
    l5_offsets: Vec<(u16, u16, u16, u16)>,
    /// Distinct DV mastering-display luminance ranges from the vdr_dm_data
    /// header (`source_min_pq`, `source_max_pq`, 12-bit PQ codes), in order of
    /// first appearance. This is the grade's own mastering display — on a
    /// Profile 7 title it can exceed the base layer's ST.2086 SEI (e.g. a
    /// 4000-nit DV grade over a 1000-nit HDR10 base).
    ///
    /// This and the three lists below are the title-stable single values,
    /// kept as every distinct value read rather than the first: a real title
    /// carries one of each, so the first entry is what the report has always
    /// shown, and a second is a splice (dovi_tool lists them all too). An
    /// RPU lacking the level adds nothing: absence is not a value.
    source_pqs: Vec<(u16, u16)>,
    l6s: Vec<L6>,
    /// L9 blocks: the source primary index plus, for the 17-byte form (index
    /// 255), the custom chromaticities (R,G,B,WP x/y in 0.15 fixed point,
    /// ÷32767).
    l9s: Vec<(u8, Option<[u16; 8]>)>,
    /// L11 blocks: (content type, white point, reference-mode flag).
    l11s: Vec<(u8, u8, bool)>,
    /// L2 trim targets in nits (self-contained: L2 carries its own target_max_pq).
    trim_targets: BTreeSet<u32>,
    /// Distinct L8 target-display indices seen; resolved to nits at finalize via
    /// `l10_targets` (custom displays) or the predefined index table.
    l8_target_indices: BTreeSet<u8>,
    /// L10-defined custom target displays: target_display_index -> peak nits.
    l10_targets: BTreeMap<u8, u32>,
    /// Scene-cut RPUs (scene_refresh_flag set) — shot count under `--full`.
    scene_cuts: usize,
    /// Per-level RPU presence counts (level -> #RPUs carrying it).
    level_counts: BTreeMap<u8, usize>,
    /// BL compatibility id known without a container dvcC — a DV XML declares its
    /// profile (so the minor digit is real, not a convention default). `None` for
    /// a raw RPU bin, which carries no compatibility id at all.
    compat_override: Option<u8>,
    /// Whether folds arrive as *every* frame in stream order (the `--full`
    /// video scan and the raw RPU-bin sidecar), enabling the consecutive-frame
    /// DM comparison behind the metadata-cadence verdict. The sampled default
    /// folds scattered frames, so it never sets this: a pair spanning a
    /// sampling gap would read as a change.
    track_consecutive: bool,
    /// Previous folded frame's DM fingerprint, when tracking consecutively.
    prev_dm_fp: Option<u64>,
    /// Consecutive-frame DM comparisons made / how many differed. Also fed
    /// directly by the DV XML path (`add_cadence_pairs`), whose fold order is
    /// per-shot rather than stream order.
    cadence_pairs: usize,
    cadence_changes: usize,
}

impl DvAggregate {
    /// Record a compatibility id known from outside a container dvcC (a DV XML's
    /// declared profile), so the label's minor digit is real rather than assumed.
    pub fn set_compat_id(&mut self, id: u8) {
        self.compat_override = Some(id);
    }

    /// Declare that every frame's RPU will be folded, in stream order, enabling
    /// the consecutive-frame DM comparison behind the metadata-cadence verdict.
    /// Callers: the `--full` video scan (all containers fold decode-order AUs)
    /// and the raw RPU-bin sidecar (runs of identical frames, in stream order).
    pub fn track_consecutive(&mut self) {
        self.track_consecutive = true;
    }

    /// Fold externally computed cadence evidence: `pairs` consecutive-frame DM
    /// comparisons of which `changes` differed. Used by the DV XML path, which
    /// walks its declared shot/edit structure instead of folding frames in
    /// stream order.
    pub fn add_cadence_pairs(&mut self, pairs: usize, changes: usize) {
        self.cadence_pairs += pairs;
        self.cadence_changes += changes;
    }

    /// Fold in one real RPU (one frame). Scene-cut count comes from the RPU's own
    /// `scene_refresh_flag`. Used by the raw RPU-bin path, which is genuinely
    /// per-frame.
    pub fn add(&mut self, rpu: &DoviRpu) {
        let scene_cuts = rpu
            .vdr_dm_data
            .as_ref()
            .map_or(0, |dm| usize::from(dm.scene_refresh_flag == 1));
        self.fold(rpu, 1, scene_cuts);
    }

    /// Fold in a representative RPU that stands for `frames` identical frames, of
    /// which `scene_cuts` are scene cuts. Lets the DV XML path collapse each shot
    /// to one RPU instead of materialising one clone per frame — the counts are
    /// weighted here so the census is identical to the per-frame expansion, at a
    /// fraction of the work.
    pub fn add_repeated(&mut self, rpu: &DoviRpu, frames: usize, scene_cuts: usize) {
        self.fold(rpu, frames, scene_cuts);
    }

    fn fold(&mut self, rpu: &DoviRpu, weight: usize, scene_cuts: usize) {
        self.rpu_count += weight;
        push_distinct(&mut self.rpu_profiles, rpu.dovi_profile);
        if self.el_type.is_none() {
            self.el_type = rpu.el_type.clone();
        }
        // Header bit depths are only parsed when the sequence-info block is
        // present (always, for an RPU libdovi accepted — validation requires
        // the depths it carries); the gate keeps a defaulted 0 from reading
        // as 8-bit if that ever changes.
        if self.vdr_bit_depth.is_none() && rpu.header.vdr_seq_info_present_flag {
            self.vdr_bit_depth = Some(8 + rpu.header.vdr_bit_depth_minus8 as u8);
        }

        let Some(dm) = &rpu.vdr_dm_data else { return };

        self.scene_cuts += scene_cuts;
        // Consecutive-frame DM comparison for the metadata-cadence verdict.
        // A run of `weight` identical frames contributes its boundary pair
        // against the previous fold plus `weight - 1` internal pairs, none of
        // which change (identical frames by construction on both callers).
        if self.track_consecutive {
            let fp = dm_fingerprint(dm);
            if let Some(prev) = self.prev_dm_fp.replace(fp) {
                self.cadence_pairs += 1;
                self.cadence_changes += usize::from(prev != fp);
            }
            self.cadence_pairs += weight.saturating_sub(1);
        }
        // Mastering-display range of the DV grade, from the DM data header.
        // Title-stable in practice; a zero max is an absent/defaulted value.
        if dm.source_max_pq > 0 {
            push_distinct(&mut self.source_pqs, (dm.source_min_pq, dm.source_max_pq));
        }
        // Per-level presence census over the levels we care about.
        for &lvl in CENSUS_LEVELS {
            if dm.level_blocks_iter(lvl).next().is_some() {
                *self.level_counts.entry(lvl).or_default() += weight;
            }
        }

        // CM version comes from the L254 block (CM v4.0 marker), not a guess.
        // Counted per RPU rather than latched, so a title carrying both kinds
        // (a spliced intro, a release-group remux) reports both.
        if let Some(ExtMetadataBlock::Level254(b)) = dm.get_block(254) {
            self.cm_v40_rpus += weight;
            self.dm_version_index.get_or_insert(b.dm_version_index);
        } else {
            self.cm_v29_rpus += weight;
        }

        for block in dm.level_blocks_iter(5) {
            if let ExtMetadataBlock::Level5(b) = block {
                let rect = (
                    b.active_area_left_offset,
                    b.active_area_right_offset,
                    b.active_area_top_offset,
                    b.active_area_bottom_offset,
                );
                if !self.l5_offsets.contains(&rect) {
                    self.l5_offsets.push(rect);
                }
            }
        }

        if let Some(ExtMetadataBlock::Level6(b)) = dm.get_block(6) {
            push_distinct(
                &mut self.l6s,
                L6 {
                    max_cll: b.max_content_light_level,
                    max_fall: b.max_frame_average_light_level,
                    max_mastering: b.max_display_mastering_luminance,
                    min_mastering: b.min_display_mastering_luminance,
                    zeroed: b.max_content_light_level == 0 && b.max_frame_average_light_level == 0,
                },
            );
        }

        if let Some(ExtMetadataBlock::Level9(b)) = dm.get_block(9) {
            let custom = (b.length > 1).then_some([
                b.source_primary_red_x,
                b.source_primary_red_y,
                b.source_primary_green_x,
                b.source_primary_green_y,
                b.source_primary_blue_x,
                b.source_primary_blue_y,
                b.source_primary_white_x,
                b.source_primary_white_y,
            ]);
            push_distinct(&mut self.l9s, (b.source_primary_index, custom));
        }

        if let Some(ExtMetadataBlock::Level11(b)) = dm.get_block(11) {
            push_distinct(&mut self.l11s, (b.content_type, b.whitepoint, b.reference_mode_flag));
        }

        // L2 trim targets: target_max_pq (12-bit PQ) -> nits.
        for block in dm.level_blocks_iter(2) {
            if let ExtMetadataBlock::Level2(b) = block {
                self.trim_targets.insert(snap_nits(pq12_to_nits(b.target_max_pq)));
            }
        }
        // L8 trims reference a target display by index; record the indices and
        // resolve them to nits at finalize — index 255 (and other custom indices)
        // is defined by an L10 block in this title, not the predefined table.
        for block in dm.level_blocks_iter(8) {
            if let ExtMetadataBlock::Level8(b) = block {
                self.l8_target_indices.insert(b.target_display_index);
            }
        }
        // L10 defines custom target displays: index -> peak luminance (12-bit PQ).
        for block in dm.level_blocks_iter(10) {
            if let ExtMetadataBlock::Level10(b) = block {
                self.l10_targets
                    .entry(b.target_display_index)
                    .or_insert_with(|| snap_nits(pq12_to_nits(b.target_max_pq)));
            }
        }
    }

    /// Finalize against the picture canvas dimensions and container DV config.
    /// `full` gates the exhaustive per-level census (only meaningful when every
    /// RPU was scanned).
    pub fn finalize(
        self,
        canvas_w: u32,
        canvas_h: u32,
        cfg: Option<&DvConfig>,
        full: bool,
        is_av1: bool,
        dual_track: bool,
    ) -> Option<DolbyVision> {
        // Require at least one parsed RPU, but trust the container dvcC/dvvC for
        // the profile *number*: libdovi's RPU profile can't express AV1 P10
        // (it reports 5/8), and the container box is authoritative anyway. For
        // raw AV1 (no container config) the DV profile is 10 by construction.
        //
        // With no config, RPUs disagreeing on the profile (a splice) leave no
        // single number to report: the label lists them all ("5 + 8"), and
        // everything keyed on one profile (the compatibility digit, the colour
        // a profile defines, the HDR10-base gate) abstains rather than picking
        // one. A config still wins outright, whatever the RPUs say.
        let rpu_profile = *self.rpu_profiles.first()?;
        let profile = match cfg {
            Some(c) => Some(c.profile),
            None if is_av1 => Some(10),
            None if self.rpu_profiles.len() > 1 => None,
            None => Some(rpu_profile),
        };

        let el_type = self.el_type.as_ref().map(|t| match t {
            DoviELType::FEL => "FEL".to_string(),
            DoviELType::MEL => "MEL".to_string(),
        });

        // Reconstructed bit depth: the header's signaled vdr_bit_depth, shown
        // only when a FEL residual exists to actually reconstruct beyond the
        // 10-bit base (P7 signals 12, P4 signals 14 — reported verbatim, never
        // assumed from the profile). MEL and single-layer RPUs signal 12 too,
        // but that is composer precision with no residual data behind it, so
        // it stays off the report rather than misreading as content depth.
        let reconstructed_bit_depth = match self.el_type {
            Some(DoviELType::FEL) => self.vdr_bit_depth,
            _ => None,
        };

        // Compat id from the container dvcC/dvvC, else a DV XML's declared
        // profile, else the profile's own definition. The fourth rung
        // (inference from the base layer's signalled VUI) needs the track's
        // colour, so it runs as a main.rs post-pass — `fill_inferred_compat`.
        let declared = cfg.and_then(|c| c.bl_compatibility_id).or(self.compat_override);
        let (compat_id, compat_source) = match profile {
            Some(p) => resolve_compat(p, declared),
            None => (None, None),
        };
        let profile_str = match profile {
            Some(p) => dv_profile_label(p, compat_id, el_type.as_deref()),
            None => mixed_profiles_label(&self.rpu_profiles),
        };

        // Presence: prefer explicit container flags (translated to the logical
        // track by `track_presence`), else derive from profile — with the same
        // dual-track override, since a folded group holds both layers whatever
        // the surviving declaration says.
        let dual_layer_profile = match profile {
            Some(p) => p == 7,
            None => self.rpu_profiles.contains(&7),
        };
        let (bl, el, rpu) = match cfg {
            Some(c) => track_presence(c, dual_track),
            None => (true, dual_layer_profile || dual_track, true),
        };

        // A dual-layer-authored RPU in an EL-less carriage: the NLQ composer
        // payload (whose MEL/FEL fingerprint is `el_type`) exists only when
        // the RPU was authored for a dual-layer (P4/P7) encode, so its
        // presence where the carriage demonstrably has no EL marks an
        // unconverted RPU — the classic custom-transcode case of a UHD-BD P7
        // RPU injected without dovi_tool `--mode 2`. Hard gates: the no-EL
        // side must be *declared* (an explicit config with el_present == 0,
        // and no folded EL stream — a dual-track group's carriage demonstrably
        // has one, hence the derived `el` rather than the raw flag) or
        // definitional (AV1, whose DV carriage is single-layer by
        // construction — the same reasoning `el` derives from above). A
        // config-less raw HEVC stream never fires (its EL may legitimately
        // ride in-band), and a metadata sidecar has no carriage to compare
        // (cfg None, not AV1). Provenance observation, not an error claim:
        // the stray payload is inert for playback.
        let no_el_carriage = match cfg {
            Some(_) => !el,
            None => is_av1,
        };
        let unconverted_dual_layer_rpu = self.el_type.is_some() && no_el_carriage;

        let structure = structure_str(el, dual_track);

        let l5_active_areas = self
            .l5_offsets
            .iter()
            .map(|&(left, right, top, bottom)| ActiveArea {
                width: canvas_w.saturating_sub(left as u32 + right as u32),
                height: canvas_h.saturating_sub(top as u32 + bottom as u32),
                left,
                right,
                top,
                bottom,
            })
            .collect();

        // A cumulative readout of what was read, never a vote: a mixed title
        // names both versions instead of picking the one that "should" win.
        let mixed_cm_versions = self.cm_v40_rpus > 0 && self.cm_v29_rpus > 0;
        let cm_version = Some(
            if mixed_cm_versions {
                "CM v2.9 + v4.0"
            } else if self.cm_v40_rpus > 0 {
                "CM v4.0"
            } else {
                "CM v2.9"
            }
            .to_string(),
        );

        let compatibility = compat_id.and_then(ccid::compatibility_label).map(str::to_string);

        let trim_targets =
            merge_trim_targets(&self.trim_targets, &self.l8_target_indices, &self.l10_targets);

        let metadata_cadence = cadence_verdict(self.cadence_pairs, self.cadence_changes);

        let census = full.then(|| DvCensus {
            scene_cuts: self.scene_cuts,
            dm_version_index: self.dm_version_index,
            level_presence: self
                .level_counts
                .iter()
                .map(|(&level, &rpus_with)| LevelPresence { level, rpus_with })
                .collect(),
        });

        // The mastering display's gamut: L9 is the RPU's only carrier of it, so
        // the recognized L9 name rides the Mastering line; "custom"/"unknown"
        // stay on the standalone L9 line instead, never guessed. A CM v2.9 RPU
        // (no L9) genuinely carries no display gamut, so its Mastering line is
        // luminance-only. The DM data header's ycc_to_rgb/rgb_to_lms matrices
        // are NOT a substitute fingerprint: they describe the *signal* space,
        // not the display — verified empirically (July 2026) across the corpus,
        // where every BT.2020-container title carries the identical BT.2020
        // rgb_to_lms set [7222, 8771, 390, ...] regardless of mastering display
        // (including P3-D65-mastered titles, both CM v2.9 ones per their BL
        // MDCV and CM v4.0 ones per their own L9), and P5/P20 carry the
        // IPTPQc2 crosstalk matrix. Don't reintroduce matrix matching.
        let l9_labels = distinct_values(self.l9s.iter().filter_map(|&(i, c)| l9_label(Some(i), c)));
        let l9_label = l9_labels.first().cloned();
        let l9_recognized =
            l9_label.clone().filter(|l| l != "custom" && l != "unknown");
        let masterings = distinct_values(self.source_pqs.iter().copied().map(source_pq_to_mastering));
        let mastering_display = masterings.first().cloned().map(|mut m| {
            m.primaries_level = l9_recognized.is_some().then_some(9);
            m.primaries = l9_recognized;
            m
        });
        let l11s: Vec<L11> = distinct_values(self.l11s.iter().map(|&(ct, wp, rm)| L11 {
            content: content_type_name(ct),
            white_point: white_point_name(wp),
            reference_mode: rm,
        }));

        // Every single-valued field that read more than one distinct value,
        // all values listed: the splice report. Absent on any title whose
        // RPUs agree, which is every real production.
        let more = |n: usize| n > 1;
        let mixed = MixedRpu {
            rpu_profile: if more(self.rpu_profiles.len()) {
                let mut p = self.rpu_profiles.clone();
                p.sort_unstable();
                p
            } else {
                Vec::new()
            },
            cm_version: if mixed_cm_versions {
                vec!["CM v2.9".to_string(), "CM v4.0".to_string()]
            } else {
                Vec::new()
            },
            mastering_display: if more(masterings.len()) { masterings } else { Vec::new() },
            l6: if more(self.l6s.len()) { self.l6s.clone() } else { Vec::new() },
            l9_mastering: if more(l9_labels.len()) { l9_labels } else { Vec::new() },
            l11: if more(l11s.len()) { l11s.clone() } else { Vec::new() },
        };

        Some(DolbyVision {
            profile: profile_str,
            compat_source,
            // Video-path fact: `main.rs` sets it once the base layer is known
            // to exist (`flag_pq_reshaping`).
            pq_reshaping: false,
            deprecated_combination: profile
                .zip(compat_id)
                .is_some_and(|(p, id)| ccid::deprecated_combination(p, id)),
            structure,
            level: cfg.and_then(|c| c.level),
            // `derived` is filled by `fill_derived_level` (main.rs only) when
            // no config declared a level: the derivation needs the track's
            // real coded dimensions and frame rate, which a metadata sidecar
            // (assumed canvas, declared-not-coded rate) doesn't have.
            level_source: cfg.and_then(|c| c.level).map(|_| LevelSource::Declared),
            bl_present: bl,
            el_present: el,
            rpu_present: rpu,
            el_type,
            unconverted_dual_layer_rpu,
            reconstructed_bit_depth,
            bl_compatibility_id: compat_id,
            compatibility,
            cm_version,
            l5_active_areas,
            l5_assumed_canvas: None,
            mastering_display,
            // Both filled after the base layer's mastering display is known
            // (`flag_fel_brightness_expansion`, `flag_mastering_primaries_mismatch`);
            // the RPU alone can't decide either.
            fel_brightness_expansion: None,
            mastering_primaries_mismatch: None,
            l6: self.l6s.first().copied(),
            l9_mastering: l9_label,
            // The three L11 fields ride one block and fill together
            // (`fold_dm`), so the triple is total whenever content is Some.
            // The reference-mode flag is the block's provenance bit (Dolby
            // patent US 2022/0264190): set = authored by the original content
            // creator, so a display may honor the APO metadata even in its
            // reference picture mode; clear = added downstream, non-reference
            // modes only. It is bitstream-only — the CM XML carries just
            // ContentType and IntendedWhitePoint, which is why Dolby's
            // metadata-levels article lists L11 with two args, not three.
            // libdovi decodes it out of the white-point byte (value 16+wp).
            l11: l11s.into_iter().next(),
            trim_targets,
            rpu_count: self.rpu_count,
            coverage: if full { Coverage::Full } else { Coverage::Sampled },
            metadata_cadence,
            census,
            mixed: (!mixed.is_empty()).then_some(mixed),
        })
    }
}

/// The most distinct values one field records. A real title carries one and a
/// splice a handful; the cap only bounds the linear `contains` against a
/// pathological per-frame-varying input under `--full` (the L5 set's shape).
const MAX_DISTINCT: usize = 32;

/// Append `v` unless already present, in order of first appearance.
fn push_distinct<T: PartialEq>(list: &mut Vec<T>, v: T) {
    if list.len() < MAX_DISTINCT && !list.contains(&v) {
        list.push(v);
    }
}

/// Distinct values in order of first appearance, compared after conversion to
/// what the report states: two raw codes that name the same nits or the same
/// gamut are one value to a reader, so they must not read as a splice.
fn distinct_values<T: PartialEq>(it: impl Iterator<Item = T>) -> Vec<T> {
    let mut out = Vec::new();
    for v in it {
        if !out.contains(&v) {
            out.push(v);
        }
    }
    out
}

/// The profile label for config-less RPUs that disagree: every number, sorted,
/// joined like the report's other multi-value lines ("5 + 8"). It carries no
/// compatibility digit, since no single profile exists to resolve one, and
/// `profile_major` reads it as no profile at all.
fn mixed_profiles_label(profiles: &[u8]) -> String {
    let mut p = profiles.to_vec();
    p.sort_unstable();
    p.iter().map(u8::to_string).collect::<Vec<_>>().join(" + ")
}

/// Fingerprint of a DM payload's *content*: every extension-metadata block
/// serialized to its exact bitstream form, plus the header's mastering range
/// (`source_min/max_pq`), hashed. `scene_refresh_flag` is deliberately outside
/// the fingerprint, so a shot's first frame — identical to the rest of the
/// shot but for that flag — compares equal. The composer/NLQ payload is also
/// outside on purpose: it can vary independently of the CM metadata (a FEL
/// residual's mapping), and cadence is a CM-authoring fact. Equality is only
/// ever checked between frames folded within one process run, so std's
/// run-seeded hasher is fine.
pub(crate) fn dm_fingerprint(dm: &VdrDmData) -> u64 {
    let mut w = BitstreamIoWriter::with_capacity(128);
    for &lvl in FINGERPRINT_LEVELS {
        for block in dm.level_blocks_iter(lvl) {
            // A block that refuses to serialize (reserved payloads) is skipped
            // on every frame alike, so it skews nothing.
            let _ = block.write(&mut w);
        }
    }
    let _ = w.byte_align();
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (dm.source_min_pq, dm.source_max_pq).hash(&mut h);
    if let Some(bytes) = w.as_slice() {
        bytes.hash(&mut h);
    }
    h.finish()
}

/// Classify the title's metadata cadence from consecutive-frame DM
/// comparisons: per-shot (values change only at scene cuts — the standard CM
/// authoring workflow) vs per-frame (each frame carries its own analysis, e.g.
/// converted or per-frame-graded metadata). The line is a quarter of the
/// pairs, not exact zero or a simple majority, because both classes carry
/// bounded slack: shot-based changes are one per shot transition, so the
/// fraction is 1/(average shot length) — corpus-observed at 0–2.6% even with
/// decode-order stragglers at open-GOP cuts — while per-frame analysis
/// produces equal neighbours over static stretches (corpus-observed at
/// 55–64%: the HLG-converted and P20 live-analysis titles) and would halve
/// again on a high-rate stream that duplicates each analysed frame, still
/// staying above a quarter. No pairs at all (a single RPU, or nothing folded
/// consecutively) yields `None`, never a guess.
fn cadence_verdict(pairs: usize, changes: usize) -> Option<MetadataCadence> {
    (pairs > 0).then(|| MetadataCadence {
        cadence: if changes * 4 >= pairs { "per-frame" } else { "per-shot" }.to_string(),
        frame_pairs: pairs,
        changed_pairs: changes,
    })
}

/// The reported layer-presence flags for the logical track a config describes.
///
/// A `DvConfig` is the verbatim carriage declaration of one *sub-stream*, and
/// on a real dual-track mux it rides the EL track/PID, whose `bl_present == 0`
/// truthfully says "no base layer *in this stream*" (it names its BL via
/// `dependency_pid`). Once that EL is folded into its base layer's group, the
/// report describes the merged logical track — which holds both layers by
/// construction: `dv_dual_track` is set only when an EL stream folded into a
/// group containing a BL (every backend), and an EL-only mux with no BL to
/// fold into keeps it false, so a genuinely BL-less stream still reports its
/// declared `bl_present == 0` here. `rpu_present` passes through: the fold
/// implies layers, not an RPU declaration.
fn track_presence(cfg: &DvConfig, dual_track: bool) -> (bool, bool, bool) {
    (cfg.bl_present || dual_track, cfg.el_present || dual_track, cfg.rpu_present)
}

/// Build a DV section from the container config alone (no RPU parse), as used
/// by `--no-rpu`. Static levels are absent since they live in the RPU.
pub fn container_only(cfg: &DvConfig, dual_track: bool) -> DolbyVision {
    // No RPU parse here, so the enhancement-layer kind (FEL/MEL) is unknown.
    // The compat id resolves through the same rungs the RPU path uses, so a
    // legacy Profile-4 descriptor with no compat nibble still reports the id
    // its profile defines.
    let (compat_id, compat_source) = resolve_compat(cfg.profile, cfg.bl_compatibility_id);
    let profile_str = dv_profile_label(cfg.profile, compat_id, None);
    let (bl, el, rpu) = track_presence(cfg, dual_track);
    DolbyVision {
        profile: profile_str,
        compat_source,
        pq_reshaping: false,
        deprecated_combination: compat_id
            .is_some_and(|id| ccid::deprecated_combination(cfg.profile, id)),
        structure: structure_str(el, dual_track),
        level: cfg.level,
        level_source: cfg.level.map(|_| LevelSource::Declared),
        bl_present: bl,
        el_present: el,
        rpu_present: rpu,
        el_type: None,
        // Requires the RPU's own composer payload as evidence, so the
        // config-only path can never establish it.
        unconverted_dual_layer_rpu: false,
        reconstructed_bit_depth: None,
        bl_compatibility_id: compat_id,
        compatibility: compat_id.and_then(ccid::compatibility_label).map(str::to_string),
        cm_version: None,
        l5_active_areas: Vec::new(),
        l5_assumed_canvas: None,
        mastering_display: None,
        fel_brightness_expansion: None,
        mastering_primaries_mismatch: None,
        l6: None,
        l9_mastering: None,
        l11: None,
        trim_targets: Vec::new(),
        rpu_count: 0,
        // No RPU was read on this path — --no-rpu, or a DV config whose track
        // yielded no parseable RPU — so the scan coverage is honestly `none`.
        coverage: Coverage::None,
        metadata_cadence: None,
        census: None,
        mixed: None,
    }
}

/// Flag likely FEL brightness expansion: the grade's own mastering display
/// (`source_max_pq`, already on `dv.mastering_display`) is meaningfully
/// brighter than the base layer's declared mastering max in nits
/// (`bl_max_nits`, from the container MDCV or the ST.2086 SEI, never the
/// RPU's own L6 fallback, which would be self-referential). Gated to FEL: a
/// MEL's residual is empty, so it can never carry brightness the BL lacks,
/// however the mastering displays differ. This is a metadata verdict only;
/// confirming the general case would mean decoding and comparing composed vs
/// BL pixels, which hdrprobe never does, so a missing flag is not proof of no
/// expansion.
pub fn flag_fel_brightness_expansion(dv: &mut DolbyVision, bl_max_nits: Option<f64>) {
    if dv.el_type.as_deref() != Some("FEL") {
        return;
    }
    // Several grade displays read (a splice): no single one to compare, so
    // the verdict abstains rather than pick one.
    if dv.mixed.as_ref().is_some_and(|m| !m.mastering_display.is_empty()) {
        return;
    }
    let Some(rpu_max) = dv.mastering_display.as_ref().map(|m| m.max_luminance) else { return };
    let Some(bl_max) = bl_max_nits.filter(|&b| b > 0.0) else { return };
    // A 10% margin separates real mastering-target steps (1000 -> 2000/4000,
    // always 2x or more) from quantisation noise between the two encodings
    // (bounded by the 4% snap tolerance), without hardcoding the canonical
    // 1000/4000 pair.
    if rpu_max > bl_max * 1.1 {
        dv.fel_brightness_expansion =
            Some(FelBrightnessExpansion { bl_max_nits: bl_max, rpu_max_nits: rpu_max });
    }
}

/// Flag a mastering-gamut disagreement: the DV grade's L9 primaries name (on
/// `dv.mastering_display`, present only when a recognized L9 filled it) differs
/// from the base layer's own declared mastering primaries (`bl_primaries`, the
/// label from a *signalled* container MDCV box or ST.2086 SEI — never the L6
/// fallback, whose primaries are the L9 itself, a self-comparison). Both names
/// come from the one shared matcher (`hdr::primaries_label` / the L9 name
/// table), so string inequality is the whole verdict — no tolerance here, the
/// matcher already absorbed quantization. Gated to L9 (`primaries_level` 9):
/// a DV XML's Level-0 fills the same field tagged 0, but that's a sidecar,
/// which has no base layer to disagree with. Either side unrecognized or
/// absent: no comparison, never a guess.
pub fn flag_mastering_primaries_mismatch(dv: &mut DolbyVision, bl_primaries: Option<&str>) {
    // Several L9 gamuts read (a splice): no single one to compare.
    if dv.mixed.as_ref().is_some_and(|m| !m.l9_mastering.is_empty()) {
        return;
    }
    let Some(l9) = dv
        .mastering_display
        .as_ref()
        .filter(|m| m.primaries_level == Some(9))
        .and_then(|m| m.primaries.as_deref())
    else {
        return;
    };
    let Some(bl) = bl_primaries else { return };
    if l9 != bl {
        dv.mastering_primaries_mismatch = Some(MasteringPrimariesMismatch {
            bl_primaries: bl.to_string(),
            rpu_primaries: l9.to_string(),
        });
    }
}

/// The Dolby Vision level table ("Dolby Vision Profiles and Levels", the
/// dsigPL table Dolby's own dlb_mp4base muxer derives levels from). Rows are
/// `(level, max pixels/second, max width)`, ascending, so the first admitting
/// row is the smallest sufficient level.
///
/// The two limits come from **different columns of the spec table, and they do
/// not agree**: the rate is the row's "Maximum pixel rate (pps)", which equals
/// its anchor format's `width x height x fps`, while the width is the row's own
/// "Maximum decoded bitstream video width (pixels)" — deliberately *wider* than
/// the anchor on levels 4 and 5 (2560 and 3840 against a 1920-wide anchor).
/// Copying the anchor's width into this column instead reads plausible and is
/// wrong: it pushes ultrawide-but-low-rate content (2560x1080@24, 3840x1600@20)
/// up two levels, because the rate axis admits the row and the width axis then
/// rejects it. Take each column from the spec, never derive one from the other.
/// The width axis also splits the equal-rate UHD@120 / 8K@30 pair (levels
/// 10/11), which is why it exists at all.
///
/// Pinned by `derived_level_is_the_smallest_admitting_pixel_rate_and_width`.
/// Identical in P&L v1.5 (Dec 2024) and in the "Dolby Vision Streams Within the
/// HTTP Live Streaming Format" v2.0 / "...MPEG-DASH Format" v2.0 carriage
/// specs, so it is not a revision-drift question.
const DV_LEVEL_LIMITS: [(u8, u64, u32); 13] = [
    (1, 22_118_400, 1280),     // rate 1280x720x24
    (2, 27_648_000, 1280),     // rate 1280x720x30
    (3, 49_766_400, 1920),     // rate 1920x1080x24
    (4, 62_208_000, 2560),     // rate 1920x1080x30, width cap 2560
    (5, 124_416_000, 3840),    // rate 1920x1080x60, width cap 3840
    (6, 199_065_600, 3840),    // rate 3840x2160x24
    (7, 248_832_000, 3840),    // rate 3840x2160x30
    (8, 398_131_200, 3840),    // rate 3840x2160x48
    (9, 497_664_000, 3840),    // rate 3840x2160x60
    (10, 995_328_000, 3840),   // rate 3840x2160x120
    (11, 995_328_000, 7680),   // rate 7680x4320x30
    (12, 1_990_656_000, 7680), // rate 7680x4320x60
    (13, 3_981_312_000, 7680), // rate 7680x4320x120
];

/// Fill a missing DV level from the coded stream's shape: the smallest level
/// of `DV_LEVEL_LIMITS` admitting `width x height x fps`, flagged via
/// `level_derived`. A declared container level always wins (the fill is gated
/// on `level == None`), and nothing is derived without real dimensions and a
/// known frame rate — never a guess.
///
/// This exists because the level is otherwise unobtainable for authentic disc
/// content: a UHD-BD M2TS signals DV via the playlist STN table, not a PMT
/// `0xB0` descriptor (only remuxes add one), and the RPU doesn't carry the
/// level either. The derivation is a pixel-rate floor only — the table's
/// bitrate/tier axis is deliberately not compared (the default probe reads a
/// bounded head window, and consumers probe truncated chunks), which matches
/// how the level is defined: the anchor-format pixel rate is the level's
/// identity, the tier a bound within it. `main.rs` is the only caller, on the
/// video path: a metadata sidecar's canvas is an *assumed* UHD and a DV XML's
/// rate is an authoring declaration, so deriving there would manufacture a
/// stream fact no stream backs.
pub fn fill_derived_level(dv: &mut DolbyVision, width: u32, height: u32, fps: Option<f64>) {
    if dv.level.is_some() || width == 0 || height == 0 {
        return;
    }
    let Some(fps) = fps.filter(|f| *f > 0.0) else { return };
    let px_rate = width as f64 * height as f64 * fps;
    let fit = DV_LEVEL_LIMITS
        .iter()
        .find(|&&(_, max_rate, max_width)| px_rate <= max_rate as f64 && width <= max_width);
    if let Some(&(level, _, _)) = fit {
        dv.level = Some(level);
        dv.level_source = Some(LevelSource::Derived);
    }
}

/// Resolve the base-layer cross-compatibility id and record where it came from.
///
/// Three of the four rungs are reachable without touching the stream's colour:
/// a `declared` id (container dvcC/dvvC/TS descriptor, or a DV CM XML's
/// `GenerateProfile`), the id the profile's own definition `spec`-fixes, or —
/// for Profile 8 alone — the ecosystem's `assumed` convention default.
///
/// The `assumed` rung deliberately resolves the *label* only and leaves
/// `bl_compatibility_id`/`compatibility` empty. The other rungs each have
/// evidence behind them; a convention has none, and filling the raw id from it
/// would break the standing rule that an absent compatibility nibble reads as
/// unknown, never as a guessed value. Profile 8 is the only profile with a
/// convention to apply: it admits three ids, mandates cross-compatibility
/// signalling, and everything from dovi_tool to mkvmerge writes `8.1` when
/// nothing says otherwise. Profiles 10 and 20 also admit several ids but have
/// no such convention, so an unresolved one keeps its bare major and no
/// provenance at all.
///
/// The fourth rung, `inferred`, needs the base layer's signalled VUI and so
/// runs later — see [`fill_inferred_compat`].
fn resolve_compat(profile: u8, declared: Option<u8>) -> (Option<u8>, Option<CompatSource>) {
    if let Some(id) = declared {
        return (Some(id), Some(CompatSource::Declared));
    }
    if let Some(id) = ccid::spec_ccid(profile) {
        return (Some(id), Some(CompatSource::Spec));
    }
    (None, (profile == 8).then_some(CompatSource::Assumed))
}

/// Complete the compatibility id from the base layer's *signalled* colour, for
/// a profile whose definition admits several and whose carriage declared none —
/// in practice a raw Profile 8 or 10 elementary stream, where no dvcC/dvvC
/// exists to carry the nibble. `main.rs` is the only caller, on the video path:
/// the deduction reads a real base layer's VUI, which a metadata-only sidecar
/// does not have (its `GenerateProfile`, when it has one, already resolved as
/// `declared`).
///
/// A resolved id here is a fact about the stream, so unlike the `assumed` rung
/// it fills `bl_compatibility_id` and `compatibility` as well as the label. An
/// ambiguous signal changes nothing, leaving whatever `resolve_compat` decided.
pub fn fill_inferred_compat(dv: &mut DolbyVision, color: &crate::model::ColorInfo) {
    if dv.bl_compatibility_id.is_some() {
        return;
    }
    let Some(profile) = profile_major(&dv.profile) else { return };
    let Some(id) = ccid::infer_ccid(profile, color) else { return };
    dv.bl_compatibility_id = Some(id);
    dv.compatibility = ccid::compatibility_label(id).map(str::to_string);
    dv.compat_source = Some(CompatSource::Inferred);
    dv.deprecated_combination = ccid::deprecated_combination(profile, id);
    dv.profile = dv_profile_label(profile, Some(id), dv.el_type.as_deref());
}

/// Flag the base layer's actual transfer characteristic as Dolby's proprietary
/// "PQ with reshaping". Two conditions, and only two: the compatibility id
/// resolves to 0, and the input is a video probe rather than a metadata sidecar
/// (`main.rs` is the only caller, which is what enforces the second).
///
/// The spec states it flatly for CCID 0 — a transfer characteristic of 16
/// "generally indicates perceptual quantization (PQ)", but "in the context of
/// Dolby Vision CCID=0 when color_matrix is 15 ... the actual proprietary
/// transfer characteristic, even when signaled with 16, is 'PQ with reshaping'"
/// (v1.5 Table 2 footnote [b], repeated in the profile 20 notes and in v1.3.2's
/// profile 5 notes).
///
/// **It does fire on an inferred id**, unlike the colour fill. The distinction
/// is not arbitrary: the colour fill would be feeding a deduction back into the
/// very signal it was deduced from, whereas this is new information the footnote
/// keys on exactly this condition, a bare Profile 10 signalling matrix 15 being
/// the footnote's own case.
///
/// **It does not fire for a metadata sidecar.** It is a fact about a base layer,
/// and a sidecar has no base layer; a DV XML's `GenerateProfile` resolves the
/// id but is an authoring target, so asserting a base layer's transfer from it
/// would state a fact the metadata does not carry.
pub fn flag_pq_reshaping(dv: &mut DolbyVision) {
    dv.pq_reshaping = dv.bl_compatibility_id.is_some_and(ccid::pq_with_reshaping);
}

/// Fill the base layer's colour description from what the Dolby Vision profile
/// and compatibility id define, for the fields nothing signalled. `main.rs` is
/// the only caller, on the video path: a metadata-only sidecar has no base layer
/// whose colour this could describe.
///
/// **Signalled always wins; this only fills absences** — and "absent" means the
/// source carried nothing or carried the explicit "unspecified" code, never that
/// it carried a code this build cannot name (the decoder marks those, and they
/// are skipped). A Profile 5 stream
/// signals its range and nothing else — its colour space cannot be expressed in
/// CICP at all, so the SPS carries "unspecified" — and a legacy Profile 4 mux
/// often omits the colour description entirely. Those gaps are what this closes.
/// Where a stream does signal a field, even one contradicting the table (the
/// corpus has a declared 8.4 signalling full range against the table's limited),
/// the signalled value stands untouched.
///
/// **Gated to a declared or spec-fixed compatibility id, never an inferred
/// one.** An inferred id was deduced *from* this very colour description, so
/// filling the description back from it would launder a deduction into three
/// fields that read as facts, and would add nothing anyway: an id inferable at
/// all implies the signal was largely present. The profile label and the colour
/// fill therefore sit at deliberately different confidence bars.
pub fn fill_derived_color(
    color: &mut crate::model::ColorInfo,
    sources: &mut crate::model::ColorSources,
    dv: &DolbyVision,
) {
    if !matches!(dv.compat_source, Some(CompatSource::Declared | CompatSource::Spec)) {
        return;
    }
    // The table row describes a *base layer*, so require one. A DV enhancement
    // layer has its own VUI — v1.3.2 gives profile 4's as `1,2,2,2,0`, which is
    // byte-identical to a profile 5 base layer and so indistinguishable from it
    // in isolation — and stating the base layer's colour over a track that has
    // no base layer would describe a stream that is not there. Every real mux
    // folds an EL into its base layer's track, so this only ever fires on an
    // EL-only input.
    if !dv.bl_present {
        return;
    }
    let (Some(profile), Some(id)) = (profile_major(&dv.profile), dv.bl_compatibility_id) else {
        return;
    };
    let Some(vui) = ccid::defined_vui(profile, id) else { return };
    let fill = |field: &mut Option<String>,
                    source: &mut Option<ColorSource>,
                    defined: Option<&str>| {
        // `ColorInfo` being empty is not enough: it is also empty when the
        // source signalled a CICP code this build has no name for, which the
        // decoder records as `UnnamedCode`. Filling over that would overwrite a
        // real signal and then claim, via `Spec`, that nothing was signalled.
        if *source == Some(ColorSource::UnnamedCode) {
            return;
        }
        if let (None, Some(v)) = (&*field, defined) {
            *field = Some(v.to_string());
            *source = Some(ColorSource::Spec);
        }
    };
    fill(&mut color.primaries, &mut sources.primaries, crate::container::cicp_primaries(vui.primaries));
    fill(&mut color.transfer, &mut sources.transfer, crate::container::cicp_transfer(vui.transfer));
    fill(&mut color.matrix, &mut sources.matrix, crate::container::cicp_matrix(vui.matrix));
    fill(
        &mut color.range,
        &mut sources.range,
        Some(crate::container::cicp_range(vui.range == 1)),
    );
}

/// The profile major from a rendered label: `"8.1"` -> 8, `"7.6 (FEL)"` -> 7,
/// `"10"` -> 10. The label is the only place the number survives on the model,
/// and its shape is fixed by `dv_profile_label` right above. Shared with the
/// two consumers of `ccid::hdr10_base`, whose Profile-8 fallback needs it.
pub(crate) fn profile_major(label: &str) -> Option<u8> {
    // A spliced title's "5 + 8" names no single profile; reading its first
    // token would quietly turn it into Profile 5 for every consumer.
    if label.contains('+') {
        return None;
    }
    label.split(['.', ' ']).next()?.parse().ok()
}

/// Format the Dolby Vision profile as `profile.compatibility` (e.g. `5.0`,
/// `7.6`, `8.1`, `9.2`, `10.4`, `20.0`), tagging the enhancement-layer kind for
/// the dual-layer profiles (4 and 7). The minor digit is the resolved
/// `dv_bl_signal_compatibility_id`, printed verbatim so an atypical id (e.g. the
/// Blu-ray Profile 7 value 6) is reported rather than clamped.
///
/// Only Profile 8 can reach this with no id at all: every profile whose
/// definition fixes one (4, 5, 7, 9, and the legacy 0-3 and 6) has already been
/// resolved by `resolve_compat`'s spec rung, and 10/20 have no convention
/// default, so they print their bare major.
fn dv_profile_label(profile: u8, compat: Option<u8>, el_type: Option<&str>) -> String {
    let base = match compat {
        Some(id) => format!("{profile}.{id}"),
        None if profile == 8 => "8.1".to_string(),
        None => profile.to_string(),
    };
    match (profile, el_type) {
        (4 | 7, Some(kind @ ("FEL" | "MEL"))) => format!("{base} ({kind})"),
        _ => base,
    }
}

/// The layer/track structure line, present only for dual-layer (Profile 7)
/// content: an enhancement layer either interleaved in one track/stream
/// (single track) or carried on a separate track/PID (dual track). Single-layer
/// profiles (5, 8, 10) have no EL, so there is no "dual layer" to describe.
fn structure_str(el_present: bool, dual_track: bool) -> Option<String> {
    if !el_present {
        return None;
    }
    Some(if dual_track {
        "Dual track, dual layer".to_string()
    } else {
        "Single track, dual layer".to_string()
    })
}

/// Resolve an L9 block to a gamut name: a predefined index through the Dolby
/// index table, a custom index (255) by matching its raw chromaticities (0.15
/// fixed point, ÷32767) against the shared gamut matcher — falling back to
/// "custom" when the coordinates match no known mastering gamut.
fn l9_label(primary: Option<u8>, custom: Option<[u16; 8]>) -> Option<String> {
    match (primary, custom) {
        (Some(255), Some(c)) => {
            let f = |x: u16, y: u16| (x as f64 / 32767.0, y as f64 / 32767.0);
            crate::hdr::primaries_label(f(c[0], c[1]), f(c[2], c[3]), f(c[4], c[5]), f(c[6], c[7]))
                .map(str::to_string)
                .or(Some("custom".to_string()))
        }
        (Some(idx), _) => Some(primary_name(idx)),
        (None, _) => None,
    }
}

fn primary_name(idx: u8) -> String {
    match idx {
        0 => "DCI-P3 D65",
        1 => "BT.709",
        2 => "BT.2020",
        3 => "SMPTE-C",
        4 => "BT.601",
        5 => "DCI-P3",
        6 => "ACES",
        7 => "S-Gamut",
        8 => "S-Gamut-3.Cine",
        _ => "unknown",
    }
    .to_string()
}

/// L11 content-type names per Dolby's "Dolby Vision IQ - Content Type Metadata
/// (L11)" knowledge-base article. 0 is a defined value ("Default": the legacy
/// consumer experience, auto-added when tools upconvert a 4.0.2 XML to 5.1.0),
/// not reserved.
fn content_type_name(t: u8) -> String {
    match t {
        0 => "Default",
        1 => "Movies",
        2 => "Game",
        3 => "Sport",
        4 => "User Generated Content",
        _ => "Unknown",
    }
    .to_string()
}

/// L11 intended white point. Dolby publishes names only for 0 (D65, the
/// default) and 8 (D93); the rest of the 0..=15 range is accepted by metafier
/// but unnamed, so it renders as the raw code rather than a guess.
fn white_point_name(wp: u8) -> String {
    match wp {
        0 => "D65".to_string(),
        8 => "D93".to_string(),
        n => format!("code {n}"),
    }
}

/// The RPU DM header's (`source_min_pq`, `source_max_pq`) pair -> luminance in
/// nits. The max snaps to the standard mastering targets (the codes are 12-bit
/// quantisations of exactly those values: 3079 ≈ 1000, 3696 ≈ 4000); the min is
/// sub-nit (e.g. code 7 ≈ 0.0001), so it's rounded to 4 decimals instead.
fn source_pq_to_mastering((min, max): (u16, u16)) -> MasteringDisplay {
    MasteringDisplay {
        max_luminance: snap_nits(pq12_to_nits(max)) as f64,
        min_luminance: (pq12_to_nits(min) * 10000.0).round() / 10000.0,
        primaries: None,
        primaries_level: None,
    }
}

/// SMPTE ST 2084 (PQ) EOTF for a 12-bit code value -> cd/m².
pub(crate) fn pq12_to_nits(code: u16) -> f64 {
    let e = (code as f64) / 4095.0;
    const M1: f64 = 2610.0 / 16384.0;
    const M2: f64 = 2523.0 / 4096.0 * 128.0;
    const C1: f64 = 3424.0 / 4096.0;
    const C2: f64 = 2413.0 / 4096.0 * 32.0;
    const C3: f64 = 2392.0 / 4096.0 * 32.0;
    let ep = e.powf(1.0 / M2);
    let num = (ep - C1).max(0.0);
    let den = C2 - C3 * ep;
    if den <= 0.0 {
        return 0.0;
    }
    10000.0 * (num / den).powf(1.0 / M1)
}

const STANDARD_NITS: &[u32] = &[
    48, 100, 150, 200, 250, 300, 400, 500, 600, 700, 800, 1000, 1500, 2000, 2500, 3000, 4000, 10000,
];

/// Snap a computed nit value to the nearest standard mastering target.
pub(crate) fn snap_nits(nits: f64) -> u32 {
    let n = nits.round() as i64;
    let mut best = n as u32;
    let mut best_d = i64::MAX;
    for &s in STANDARD_NITS {
        let d = (s as i64 - n).abs();
        // Within 4% (or 10 nits at the low end) snaps to the standard value.
        let tol = ((s as f64) * 0.04).max(10.0) as i64;
        if d <= tol && d < best_d {
            best_d = d;
            best = s;
        }
    }
    best
}

/// Dolby L8 `target_display_index` -> nits, for the predefined targets.
///
/// Values verified against metafier 5.5.0's canonical target-display table
/// (redefining a referenced target in a CM XML makes `--validate` warn with
/// the canonical `pq(0,N)`/`gamma_dci(0,N)` definition; probed per index).
/// 16/18/21 are 48-nit theatrical projector targets and 42 is the 108-nit
/// Dolby Cinema target — the index never encodes nits directly. Indices
/// metafier doesn't define (e.g. 20/22/23, which belong to the *mastering*
/// display ID namespace) are absent on purpose: dropped, never guessed.
fn l8_index_to_nits(idx: u8) -> Option<u32> {
    Some(match idx {
        1 => 100,
        16 | 18 | 21 => 48,
        24 | 25 => 300,
        27 | 28 => 600,
        37 | 38 => 2000,
        42 => 108,
        48 | 49 => 1000,
        _ => return None,
    })
}

/// Resolve an L8 trim's `target_display_index` to a peak-nits value. A custom
/// index (255, and any other display defined by an L10 block in this title) is
/// looked up in the per-title L10 map; otherwise the predefined index table is
/// used. `None` when neither knows it — the value is never guessed.
fn resolve_l8_nits(idx: u8, l10_targets: &BTreeMap<u8, u32>) -> Option<u32> {
    l10_targets.get(&idx).copied().or_else(|| l8_index_to_nits(idx))
}

/// Merge the read L2/L8 trim targets and the title's L10-defined target
/// displays into the rendered set. L8 indices resolve to nits via the L10 map
/// (a custom index like 255 is defined by an L10 block in this title) or the
/// predefined table; an index with neither can't be stated in nits, so it's
/// dropped rather than guessed. Each nit value keeps the set of levels that
/// produced it, so a value present in both L2 and L8 reads `[L2/L8]`.
///
/// An L10-defined display counts as an L8 target whether or not a read L8
/// referenced it: L2 is self-contained (it carries its target's nits
/// directly), so a display index is a CM v4.0 (L8) mechanism by construction —
/// an L10 definition can serve nothing else. And unlike the per-shot trims,
/// the definition rides every RPU's global extension payload (it is the
/// compiled form of the CM XML's Level-0 target-display list — the displays
/// trims were authored for), so it is title-level evidence independent of
/// which shots a sample read. L10 itself never appears as a provenance tag;
/// it is bitstream plumbing, not a trim level.
fn merge_trim_targets(
    l2_nits: &BTreeSet<u32>,
    l8_indices: &BTreeSet<u8>,
    l10_targets: &BTreeMap<u8, u32>,
) -> Vec<TrimTarget> {
    let mut target_levels: BTreeMap<u32, BTreeSet<u8>> = BTreeMap::new();
    for &nits in l2_nits {
        target_levels.entry(nits).or_default().insert(2);
    }
    for &idx in l8_indices {
        if let Some(nits) = resolve_l8_nits(idx, l10_targets) {
            target_levels.entry(nits).or_default().insert(8);
        }
    }
    for &nits in l10_targets.values() {
        target_levels.entry(nits).or_default().insert(8);
    }
    target_levels
        .into_iter()
        .map(|(nits, levels)| TrimTarget { nits, levels: levels.into_iter().collect() })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_pq_decodes_the_common_mastering_ranges() {
        // The 12-bit PQ codes real titles carry: 3079/3696 are the quantised
        // 1000/4000-nit peaks (the P7 "1000-nit BL, 4000-nit grade" case), and
        // min code 7 is the ubiquitous 0.0001 cd/m² floor.
        let m = source_pq_to_mastering((7, 3079));
        assert_eq!(m.max_luminance, 1000.0);
        assert_eq!(m.min_luminance, 0.0001);
        let m = source_pq_to_mastering((7, 3696));
        assert_eq!(m.max_luminance, 4000.0);
        // Profile 8.4 (HLG) convention: 62/3079 -> 0.005 / 1000 nits.
        let m = source_pq_to_mastering((62, 3079));
        assert_eq!(m.min_luminance, 0.005);
    }

    #[test]
    fn l9_custom_chromaticities_match_known_gamuts() {
        // Index 255 carries raw 0.15 fixed-point chromaticities: P3 D65 encodes
        // as round(coord × 32767). Matched through the shared gamut matcher so
        // a custom-coded standard gamut still gets its name.
        let q = |v: f64| (v * 32767.0).round() as u16;
        let p3d65 = [
            q(0.680), q(0.320), q(0.265), q(0.690), q(0.150), q(0.060), q(0.3127), q(0.3290),
        ];
        assert_eq!(l9_label(Some(255), Some(p3d65)).as_deref(), Some("DCI-P3 D65"));
        // Off-gamut coordinates fall back to "custom", never a guessed name.
        let odd = [q(0.7), q(0.3), q(0.2), q(0.7), q(0.14), q(0.05), q(0.30), q(0.32)];
        assert_eq!(l9_label(Some(255), Some(odd)).as_deref(), Some("custom"));
        // Predefined indices keep the table name; no L9 at all stays None.
        assert_eq!(l9_label(Some(0), None).as_deref(), Some("DCI-P3 D65"));
        assert_eq!(l9_label(None, None), None);
    }

    #[test]
    fn l8_index_255_resolves_via_l10_definition() {
        // Profile 20's L8 trims reference target display 255, which is defined by
        // an L10 block (target_max_pq 2547 ≈ 300 nits) — not the predefined table.
        let l10 = BTreeMap::from([(255u8, 300u32)]);
        assert_eq!(resolve_l8_nits(255, &l10), Some(300), "custom index from L10");
        assert_eq!(resolve_l8_nits(255, &BTreeMap::new()), None, "no L10 → not guessed");
    }

    #[test]
    fn l8_predefined_index_still_resolves_without_l10() {
        // A predefined index keeps its table value; an unknown one with no L10 def
        // yields nothing rather than a made-up number.
        assert_eq!(resolve_l8_nits(27, &BTreeMap::new()), Some(600));
        assert_eq!(resolve_l8_nits(200, &BTreeMap::new()), None);
    }

    #[test]
    fn l8_predefined_table_matches_dolby_canon() {
        // Metafier-verified canonical targets. Index 48 is the 1000-nit P3 D65
        // home target (a real disc: Speed Racer UHD carries L8 TIDs {1, 48});
        // the actual 48-nit displays are the theatrical 16/18/21. Mastering-
        // display-namespace IDs (20/22/23) must stay unmapped, not guessed.
        let none = BTreeMap::new();
        assert_eq!(resolve_l8_nits(48, &none), Some(1000));
        assert_eq!(resolve_l8_nits(49, &none), Some(1000));
        for cinema in [16, 18, 21] {
            assert_eq!(resolve_l8_nits(cinema, &none), Some(48));
        }
        assert_eq!(resolve_l8_nits(42, &none), Some(108), "Dolby Cinema");
        assert_eq!(resolve_l8_nits(28, &none), Some(600), "600-nit BT.2020");
        for unmapped in [20, 22, 23] {
            assert_eq!(resolve_l8_nits(unmapped, &none), None);
        }
    }

    #[test]
    fn reconstructed_bit_depth_is_signaled_and_fel_gated() {
        // DoviRpu has private fields, so it can't be built by struct literal
        // here; default-then-mutate the public ones the aggregate reads.
        let rpu = |el_type: Option<DoviELType>, seq_info: bool, vdr_minus8: u64| {
            let mut r = DoviRpu::default();
            r.dovi_profile = 7;
            r.el_type = el_type;
            r.header.vdr_seq_info_present_flag = seq_info;
            r.header.vdr_bit_depth_minus8 = vdr_minus8;
            r
        };
        let finalize = |r: DoviRpu| {
            let mut agg = DvAggregate::default();
            agg.add(&r);
            agg.finalize(3840, 2160, None, false, false, false).unwrap()
        };

        // A P7 FEL reports the header's signaled 12-bit VDR depth.
        let dv = finalize(rpu(Some(DoviELType::FEL), true, 4));
        assert_eq!(dv.reconstructed_bit_depth, Some(12));
        // A P4 FEL signals 14-bit (corpus-verified); reported verbatim, never
        // assumed to be 12 from "FEL".
        let dv = finalize(rpu(Some(DoviELType::FEL), true, 6));
        assert_eq!(dv.reconstructed_bit_depth, Some(14));
        // MEL signals a vdr depth too, but its residual is empty — composer
        // precision, not content depth — so the field stays absent.
        let dv = finalize(rpu(Some(DoviELType::MEL), true, 4));
        assert_eq!(dv.reconstructed_bit_depth, None);
        // Single-layer (no EL type): absent.
        let dv = finalize(rpu(None, true, 4));
        assert_eq!(dv.reconstructed_bit_depth, None);
        // No sequence-info block: the defaulted 0 must not read as "8-bit".
        let dv = finalize(rpu(Some(DoviELType::FEL), false, 0));
        assert_eq!(dv.reconstructed_bit_depth, None);
    }

    #[test]
    fn unconverted_dual_layer_rpu_needs_nlq_and_an_el_less_carriage() {
        let rpu = |el_type: Option<DoviELType>| {
            let mut r = DoviRpu::default();
            r.dovi_profile = 7;
            r.el_type = el_type;
            r
        };
        let cfg = |profile: u8, el_present: bool| DvConfig {
            profile,
            level: None,
            bl_present: true,
            el_present,
            rpu_present: true,
            bl_compatibility_id: Some(6),
        };
        let finalize = |r: DoviRpu, cfg: Option<&DvConfig>, is_av1: bool| {
            let mut agg = DvAggregate::default();
            agg.add(&r);
            agg.finalize(3840, 2160, cfg, false, is_av1, false).unwrap()
        };

        // The motivating case: a UHD-BD P7 MEL RPU injected into an AV1 mux
        // whose dvvC declares no EL (mkvmerge then writes profile 10 with the
        // RPU-guessed compat 6, the out-of-spec "10.6").
        let dv = finalize(rpu(Some(DoviELType::MEL)), Some(&cfg(10, false)), true);
        assert!(dv.unconverted_dual_layer_rpu);
        // The HEVC sibling: an unconverted FEL RPU under a single-layer dvcC.
        let dv = finalize(rpu(Some(DoviELType::FEL)), Some(&cfg(8, false)), false);
        assert!(dv.unconverted_dual_layer_rpu);
        // A real dual-layer mux declares its EL: never flagged.
        let dv = finalize(rpu(Some(DoviELType::FEL)), Some(&cfg(7, true)), false);
        assert!(!dv.unconverted_dual_layer_rpu);
        // A properly converted RPU carries no NLQ payload: nothing to flag.
        let dv = finalize(rpu(None), Some(&cfg(8, false)), false);
        assert!(!dv.unconverted_dual_layer_rpu);
        // Config-less raw HEVC may carry its EL in-band (a P7 BL+EL Annex-B
        // stream) — and a metadata-only RPU sidecar shares this state with no
        // carriage to compare at all: never inferred for either.
        let dv = finalize(rpu(Some(DoviELType::MEL)), None, false);
        assert!(!dv.unconverted_dual_layer_rpu);
        // Config-less raw AV1 is single-layer by construction: flagged.
        let dv = finalize(rpu(Some(DoviELType::MEL)), None, true);
        assert!(dv.unconverted_dual_layer_rpu);
    }

    #[test]
    fn derived_level_is_the_smallest_admitting_pixel_rate_and_width() {
        let derive = |w: u32, h: u32, fps: Option<f64>| {
            let cfg = DvConfig {
                profile: 7,
                level: None,
                bl_present: true,
                el_present: true,
                rpu_present: true,
                bl_compatibility_id: Some(6),
            };
            let mut dv = container_only(&cfg, false);
            fill_derived_level(&mut dv, w, h, fps);
            (dv.level, dv.level_source)
        };
        let derived = Some(LevelSource::Derived);

        // The motivating case: a genuine UHD-BD clip (no PMT descriptor),
        // 3840x2160 @ 23.976 — just under level 6's anchor rate.
        assert_eq!(derive(3840, 2160, Some(24000.0 / 1001.0)), (Some(6), derived));
        // Each anchor format sits exactly at its own level's bound.
        assert_eq!(derive(1280, 720, Some(24.0)), (Some(1), derived));
        assert_eq!(derive(1920, 1080, Some(24.0)), (Some(3), derived));
        assert_eq!(derive(1920, 1080, Some(30000.0 / 1001.0)), (Some(4), derived));
        assert_eq!(derive(3840, 2160, Some(60000.0 / 1001.0)), (Some(9), derived));
        assert_eq!(derive(3840, 2160, Some(120.0)), (Some(10), derived));
        // The equal-rate UHD@120 / 8K@30 pair splits on the width axis.
        assert_eq!(derive(7680, 4320, Some(30.0)), (Some(11), derived));
        assert_eq!(derive(7680, 4320, Some(120.0)), (Some(13), derived));

        // Levels 4 and 5 admit pictures *wider* than their rate anchor: their
        // spec width caps are 2560 and 3840 against a 1920-wide anchor format.
        // Ultrawide-but-low-rate content is the case that separates the spec's
        // width column from the anchor's width, so pin all three rows.
        // 2560x900x24 = 55,296,000 pps, inside level 4's 62,208,000.
        assert_eq!(derive(2560, 900, Some(24.0)), (Some(4), derived));
        // 2560x1080x24 = 66,355,200 pps, past level 4, inside level 5's rate.
        assert_eq!(derive(2560, 1080, Some(24.0)), (Some(5), derived));
        // 3840x1600x20 = 122,880,000 pps, just inside level 5's 124,416,000,
        // at exactly its 3840 width cap.
        assert_eq!(derive(3840, 1600, Some(20.0)), (Some(5), derived));
        // The width cap is still a real bound: one pixel over level 5's 3840
        // falls through to level 11, the next row admitting a wider picture.
        assert_eq!(derive(3841, 1600, Some(20.0)), (Some(11), derived));
        // Beyond the table: absent, never a guess.
        assert_eq!(derive(7680, 4320, Some(144.0)), (None, None));
        // No frame rate / degenerate dimensions: absent, never a guess.
        assert_eq!(derive(3840, 2160, None), (None, None));
        assert_eq!(derive(3840, 2160, Some(0.0)), (None, None));
        assert_eq!(derive(0, 0, Some(24.0)), (None, None));

        // A declared container level always wins, tagged `declared`.
        let cfg = DvConfig {
            profile: 7,
            level: Some(9),
            bl_present: true,
            el_present: true,
            rpu_present: true,
            bl_compatibility_id: Some(6),
        };
        let mut dv = container_only(&cfg, false);
        fill_derived_level(&mut dv, 3840, 2160, Some(24000.0 / 1001.0));
        assert_eq!((dv.level, dv.level_source), (Some(9), Some(LevelSource::Declared)));
    }

    #[test]
    fn dual_track_fold_reports_the_logical_tracks_layers() {
        // On a real dual-track mux the surviving config is the EL sub-stream's
        // declaration (dvcC / TS 0xB0 with bl_present == 0, truthful for that
        // stream's own carriage) — but the merged report describes the logical
        // track, which holds both layers by construction of the fold.
        let el_cfg = DvConfig {
            profile: 7,
            level: Some(6),
            bl_present: false,
            el_present: true,
            rpu_present: true,
            bl_compatibility_id: Some(6),
        };
        let finalize = |cfg: &DvConfig, dual_track: bool| {
            let mut agg = DvAggregate::default();
            let mut r = DoviRpu::default();
            r.dovi_profile = 7;
            agg.add(&r);
            agg.finalize(3840, 2160, Some(cfg), false, false, dual_track).unwrap()
        };

        let dv = finalize(&el_cfg, true);
        assert!(dv.bl_present && dv.el_present && dv.rpu_present);
        assert_eq!(dv.structure.as_deref(), Some("Dual track, dual layer"));
        // A genuinely BL-less input (EL-only cut, nothing folded) keeps its
        // declared absence.
        let dv = finalize(&el_cfg, false);
        assert!(!dv.bl_present);

        // The --no-rpu config-only path follows the same rule.
        let dv = container_only(&el_cfg, true);
        assert!(dv.bl_present && dv.el_present);
        assert_eq!(dv.structure.as_deref(), Some("Dual track, dual layer"));
        assert!(!container_only(&el_cfg, false).bl_present);

        // A dual-track group's carriage demonstrably has an EL, so a config
        // declaring none must not fire the unconverted-RPU verdict there.
        let bl_cfg = DvConfig { bl_present: true, el_present: false, ..el_cfg.clone() };
        let finalize_mel = |cfg: &DvConfig, dual_track: bool| {
            let mut agg = DvAggregate::default();
            let mut r = DoviRpu::default();
            r.dovi_profile = 7;
            r.el_type = Some(DoviELType::MEL);
            agg.add(&r);
            agg.finalize(3840, 2160, Some(cfg), false, false, dual_track).unwrap()
        };
        assert!(!finalize_mel(&bl_cfg, true).unconverted_dual_layer_rpu);
        assert!(finalize_mel(&bl_cfg, false).unconverted_dual_layer_rpu);
    }

    #[test]
    fn fel_brightness_expansion_needs_fel_and_a_brighter_grade() {
        let dv = |el: Option<&str>, rpu_max: f64| {
            let cfg = DvConfig {
                profile: 7,
                level: None,
                bl_present: true,
                el_present: true,
                rpu_present: true,
                bl_compatibility_id: Some(6),
            };
            let mut d = container_only(&cfg, false);
            d.el_type = el.map(str::to_string);
            d.mastering_display = Some(MasteringDisplay {
                max_luminance: rpu_max,
                min_luminance: 0.0001,
                primaries: None,
                primaries_level: None,
            });
            d
        };
        // The canonical case: a 4000-nit FEL grade over a 1000-nit HDR10 base.
        let mut d = dv(Some("FEL"), 4000.0);
        flag_fel_brightness_expansion(&mut d, Some(1000.0));
        let x = d.fel_brightness_expansion.expect("expansion flagged");
        assert_eq!((x.bl_max_nits, x.rpu_max_nits), (1000.0, 4000.0));
        // A MEL's residual is empty; it can never out-bright the BL.
        let mut d = dv(Some("MEL"), 4000.0);
        flag_fel_brightness_expansion(&mut d, Some(1000.0));
        assert!(d.fel_brightness_expansion.is_none());
        // Matching targets (and sub-margin noise) stay unflagged.
        let mut d = dv(Some("FEL"), 4000.0);
        flag_fel_brightness_expansion(&mut d, Some(4000.0));
        assert!(d.fel_brightness_expansion.is_none());
        let mut d = dv(Some("FEL"), 1000.0);
        flag_fel_brightness_expansion(&mut d, Some(994.0));
        assert!(d.fel_brightness_expansion.is_none());
        // No (or zeroed) BL mastering: no comparison, never a guess.
        let mut d = dv(Some("FEL"), 4000.0);
        flag_fel_brightness_expansion(&mut d, None);
        assert!(d.fel_brightness_expansion.is_none());
        let mut d = dv(Some("FEL"), 4000.0);
        flag_fel_brightness_expansion(&mut d, Some(0.0));
        assert!(d.fel_brightness_expansion.is_none());
    }

    #[test]
    fn mastering_primaries_mismatch_needs_l9_and_a_differing_signalled_label() {
        let dv = |primaries: Option<&str>, level: Option<u8>| {
            let cfg = DvConfig {
                profile: 8,
                level: None,
                bl_present: true,
                el_present: false,
                rpu_present: true,
                bl_compatibility_id: Some(1),
            };
            let mut d = container_only(&cfg, false);
            d.mastering_display = Some(MasteringDisplay {
                max_luminance: 4000.0,
                min_luminance: 0.0001,
                primaries: primaries.map(str::to_string),
                primaries_level: level,
            });
            d
        };
        // The classic drift: a BT.2020-claiming MDCV over a P3-D65 L9.
        let mut d = dv(Some("DCI-P3 D65"), Some(9));
        flag_mastering_primaries_mismatch(&mut d, Some("BT.2020"));
        let m = d.mastering_primaries_mismatch.expect("mismatch flagged");
        assert_eq!((m.bl_primaries.as_str(), m.rpu_primaries.as_str()), ("BT.2020", "DCI-P3 D65"));
        // Agreement stays unflagged.
        let mut d = dv(Some("DCI-P3 D65"), Some(9));
        flag_mastering_primaries_mismatch(&mut d, Some("DCI-P3 D65"));
        assert!(d.mastering_primaries_mismatch.is_none());
        // No recognized L9 (a CM v2.9 luminance-only display): no comparison.
        let mut d = dv(None, None);
        flag_mastering_primaries_mismatch(&mut d, Some("BT.2020"));
        assert!(d.mastering_primaries_mismatch.is_none());
        // A non-L9 provenance (a DV XML's Level-0) never fires the flag.
        let mut d = dv(Some("DCI-P3 D65"), Some(0));
        flag_mastering_primaries_mismatch(&mut d, Some("BT.2020"));
        assert!(d.mastering_primaries_mismatch.is_none());
        // No signalled BL primaries (unrecognized or absent MDCV): silent.
        let mut d = dv(Some("DCI-P3 D65"), Some(9));
        flag_mastering_primaries_mismatch(&mut d, None);
        assert!(d.mastering_primaries_mismatch.is_none());
    }

    #[test]
    fn l10_definition_overrides_predefined_table() {
        // If a title redefines a predefined index via L10, the title's own
        // definition wins (it describes the actual target on this master).
        let l10 = BTreeMap::from([(27u8, 1000u32)]);
        assert_eq!(resolve_l8_nits(27, &l10), Some(1000));
    }

    #[test]
    fn l10_defined_target_missing_from_read_trims_is_surfaced_as_l8() {
        // A custom 300-nit display defined by L10 whose L8 trims were never
        // read (buried in unsampled shots): the definition is global — it rides
        // every RPU — and a display index is an L8-only mechanism, so the
        // target renders as an L8 target.
        let l10 = BTreeMap::from([(255u8, 300u32)]);
        let targets = merge_trim_targets(&BTreeSet::new(), &BTreeSet::new(), &l10);
        assert_eq!(targets.len(), 1);
        assert_eq!((targets[0].nits, targets[0].levels.as_slice()), (300, &[8u8][..]));
        // A read L8 for the same display dedupes into the same entry.
        let targets = merge_trim_targets(&BTreeSet::new(), &BTreeSet::from([255u8]), &l10);
        assert_eq!(targets.len(), 1);
        assert_eq!((targets[0].nits, targets[0].levels.as_slice()), (300, &[8u8][..]));
    }

    /// The shared real RPU (a dovi_tool `.bin` payload): the cadence tests
    /// need genuine DM data with extension blocks behind the fingerprint.
    fn real_rpu() -> DoviRpu {
        crate::dv::rpu::parse_avc_rpu(crate::dv::rpu::TEST_AVC_RPU_NAL).expect("test RPU parses")
    }

    /// The same RPU with its L1 analysis nudged — a frame carrying its own
    /// per-frame values.
    fn edited_rpu() -> DoviRpu {
        let mut r = real_rpu();
        let dm = r.vdr_dm_data.as_mut().expect("test RPU has DM data");
        match dm.level_blocks_iter_mut(1).next() {
            Some(ExtMetadataBlock::Level1(b)) => b.avg_pq ^= 1,
            _ => panic!("test RPU carries an L1 block"),
        }
        r
    }

    /// The shared real RPU forced to one CM version: with the CM v4.0
    /// extension payload (whose L254 block is the marker the readout keys on)
    /// or without it, which is exactly what a CM v2.9 RPU is.
    fn rpu_cm(v40: bool) -> DoviRpu {
        use dolby_vision::rpu::extension_metadata::{CmV40DmData, DmData};
        let mut r = real_rpu();
        let dm = r.vdr_dm_data.as_mut().expect("test RPU has DM data");
        dm.cmv40_metadata = v40.then(|| DmData::V40(CmV40DmData::default_safe()));
        assert_eq!(dm.get_block(254).is_some(), v40, "fixture carries L254 iff v4.0");
        r
    }

    #[test]
    fn cm_version_is_a_cumulative_readout_never_a_vote() {
        let fold = |rpus: &[(bool, usize)], full: bool| {
            let mut agg = DvAggregate::default();
            for &(v40, frames) in rpus {
                agg.add_repeated(&rpu_cm(v40), frames, 0);
            }
            agg.finalize(3840, 2160, None, full, false, false).unwrap()
        };
        let cm_mixed = |dv: &DolbyVision| dv.mixed.as_ref().map(|m| m.cm_version.clone());
        // Uniform titles keep their single version, with no splice report.
        let dv = fold(&[(true, 10)], false);
        assert_eq!(dv.cm_version.as_deref(), Some("CM v4.0"));
        assert!(dv.mixed.is_none(), "a uniform title reports no splice");
        let dv = fold(&[(false, 10)], false);
        assert_eq!(dv.cm_version.as_deref(), Some("CM v2.9"));
        assert!(dv.mixed.is_none(), "a uniform title reports no splice");
        // The issue #14 shape: a short v4.0 intro ahead of a v2.9 body. A vote
        // would say v2.9 and the old latch said v4.0; the readout names both,
        // however lopsided the split and in either order.
        for rpus in [[(true, 48), (false, 200_000)], [(false, 200_000), (true, 1)]] {
            for full in [false, true] {
                let dv = fold(&rpus, full);
                assert_eq!(dv.cm_version.as_deref(), Some("CM v2.9 + v4.0"));
                assert_eq!(cm_mixed(&dv), Some(vec!["CM v2.9".to_string(), "CM v4.0".to_string()]));
            }
        }
        // The intro's L254 sub-version is still reported: it is in the file.
        assert_eq!(fold(&[(true, 1), (false, 5)], true).census.unwrap().dm_version_index, Some(2));
    }

    /// A CM v4.0 RPU varied in the title-stable single values a splice can
    /// disagree on: RPU profile, DM-header mastering max, L6 MaxCLL, L9 index.
    fn rpu_varied(profile: u8, max_pq: u16, max_cll: u16, l9: u8) -> DoviRpu {
        let mut r = rpu_cm(true);
        r.dovi_profile = profile;
        let dm = r.vdr_dm_data.as_mut().unwrap();
        dm.source_max_pq = max_pq;
        dm.replace_metadata_level(ExtMetadataBlock::Level6(
            dolby_vision::rpu::extension_metadata::blocks::ExtMetadataBlockLevel6 {
                max_display_mastering_luminance: 1000,
                min_display_mastering_luminance: 1,
                max_content_light_level: max_cll,
                max_frame_average_light_level: 100,
            },
        ))
        .unwrap();
        match dm.get_block_mut(9) {
            Some(ExtMetadataBlock::Level9(b)) => b.source_primary_index = l9,
            _ => panic!("CM v4.0 fixture carries L9"),
        }
        r
    }

    #[test]
    fn a_splice_lists_every_distinct_value_and_keeps_the_first() {
        let fold = |rpus: &[&DoviRpu], cfg: Option<&DvConfig>| {
            let mut agg = DvAggregate::default();
            for r in rpus {
                agg.add(r);
            }
            agg.finalize(3840, 2160, cfg, false, false, false).unwrap()
        };
        let intro = rpu_varied(8, 3079, 1051, 0); // 1000 nits, DCI-P3 D65
        let body = rpu_varied(7, 3696, 224, 2); // 4000 nits, BT.2020
        // Repeats of one value are one value: no splice.
        assert!(fold(&[&body, &body, &body], None).mixed.is_none());

        let dv = fold(&[&intro, &body, &intro, &body], None);
        let m = dv.mixed.as_ref().expect("a splice is reported");
        assert_eq!(m.rpu_profile, vec![7, 8], "sorted profile numbers");
        assert!(m.cm_version.is_empty(), "both pieces are CM v4.0");
        let lum: Vec<f64> = m.mastering_display.iter().map(|d| d.max_luminance).collect();
        assert_eq!(lum, vec![1000.0, 4000.0], "first-appearance order");
        assert!(m.mastering_display.iter().all(|d| d.primaries.is_none()), "gamuts list apart");
        assert_eq!(m.l6.iter().map(|l| l.max_cll).collect::<Vec<_>>(), vec![1051, 224]);
        assert_eq!(m.l9_mastering, vec!["DCI-P3 D65".to_string(), "BT.2020".to_string()]);
        // The single fields keep the first value read, exactly as before.
        let md = dv.mastering_display.as_ref().unwrap();
        assert_eq!((md.max_luminance, md.primaries.as_deref()), (1000.0, Some("DCI-P3 D65")));
        assert_eq!(dv.l6.unwrap().max_cll, 1051);

        // No config: no single profile exists, so the label lists both and
        // nothing resolves from one (no digit, no provenance, no major).
        assert_eq!(dv.profile, "7 + 8");
        assert_eq!((dv.bl_compatibility_id, dv.compat_source), (None, None));
        assert_eq!(profile_major(&dv.profile), None);
        assert!(dv.el_present, "a Profile 7 RPU still implies the in-band EL");
        // A config keeps the profile authoritative; the RPUs' list stays.
        let cfg = DvConfig {
            profile: 8,
            level: None,
            bl_present: true,
            el_present: false,
            rpu_present: true,
            bl_compatibility_id: Some(1),
        };
        let dv = fold(&[&intro, &body], Some(&cfg));
        assert_eq!(dv.profile, "8.1");
        assert_eq!(dv.mixed.unwrap().rpu_profile, vec![7, 8]);
    }

    #[test]
    fn single_value_verdicts_abstain_on_a_splice() {
        let cfg = DvConfig {
            profile: 7,
            level: None,
            bl_present: true,
            el_present: true,
            rpu_present: true,
            bl_compatibility_id: Some(6),
        };
        let splice = |field: &str| {
            let mut d = container_only(&cfg, false);
            d.el_type = Some("FEL".to_string());
            d.mastering_display = Some(MasteringDisplay {
                max_luminance: 4000.0,
                min_luminance: 0.0001,
                primaries: Some("DCI-P3 D65".to_string()),
                primaries_level: Some(9),
            });
            let mut m = MixedRpu::default();
            match field {
                "lum" => m.mastering_display = vec![MasteringDisplay {
                    max_luminance: 1000.0,
                    min_luminance: 0.0001,
                    primaries: None,
                    primaries_level: None,
                }; 2],
                _ => m.l9_mastering = vec!["DCI-P3 D65".to_string(), "BT.2020".to_string()],
            }
            d.mixed = Some(m);
            d
        };
        // Each verdict would fire on the first value read; with several, it
        // has no single one to compare and stays silent.
        let mut d = splice("lum");
        flag_fel_brightness_expansion(&mut d, Some(1000.0));
        assert!(d.fel_brightness_expansion.is_none());
        let mut d = splice("l9");
        flag_mastering_primaries_mismatch(&mut d, Some("BT.2020"));
        assert!(d.mastering_primaries_mismatch.is_none());
        // And the same values unmixed do fire, so the gate is the cause.
        let mut d = splice("lum");
        d.mixed = None;
        flag_fel_brightness_expansion(&mut d, Some(1000.0));
        flag_mastering_primaries_mismatch(&mut d, Some("BT.2020"));
        assert!(d.fel_brightness_expansion.is_some() && d.mastering_primaries_mismatch.is_some());
    }

    #[test]
    fn dm_fingerprint_tracks_content_not_the_scene_flag() {
        let base = real_rpu();
        let base_fp = dm_fingerprint(base.vdr_dm_data.as_ref().unwrap());
        // The scene_refresh_flag is a cut marker, not content: a shot's first
        // frame must fingerprint equal to the rest of its shot.
        let mut flagged = real_rpu();
        flagged.vdr_dm_data.as_mut().unwrap().scene_refresh_flag ^= 1;
        assert_eq!(dm_fingerprint(flagged.vdr_dm_data.as_ref().unwrap()), base_fp);
        // A changed analysis value must change the fingerprint.
        let edited = edited_rpu();
        assert_ne!(dm_fingerprint(edited.vdr_dm_data.as_ref().unwrap()), base_fp);
    }

    #[test]
    fn cadence_counts_pairs_across_folds_and_weighted_runs() {
        let base = real_rpu();
        let edited = edited_rpu();
        let mut agg = DvAggregate::default();
        agg.track_consecutive();
        agg.add_repeated(&base, 10, 1); // a shot: run of 10 identical frames
        agg.add(&edited); // one frame carrying its own values
        agg.add_repeated(&base, 3, 0); // back to the shot's values
        let dv = agg.finalize(3840, 2160, None, true, false, false).unwrap();
        let cad = dv.metadata_cadence.expect("consecutive folds yield a verdict");
        // 9 internal pairs, boundary (change), boundary (change), 2 internal.
        assert_eq!((cad.frame_pairs, cad.changed_pairs), (13, 2));
        assert_eq!(cad.cadence, "per-shot");
    }

    #[test]
    fn cadence_frequent_changes_read_per_frame() {
        let base = real_rpu();
        let edited = edited_rpu();
        let mut agg = DvAggregate::default();
        agg.track_consecutive();
        for _ in 0..3 {
            agg.add(&base);
            agg.add(&edited);
        }
        let dv = agg.finalize(3840, 2160, None, true, false, false).unwrap();
        let cad = dv.metadata_cadence.unwrap();
        assert_eq!((cad.frame_pairs, cad.changed_pairs), (5, 5));
        assert_eq!(cad.cadence, "per-frame");
        // Per-frame analysis riding duplicated frames (a high-rate stream
        // repeating each analysed frame) changes at only ~half of all pairs;
        // still comfortably past the quarter line.
        let mut agg = DvAggregate::default();
        agg.track_consecutive();
        for _ in 0..3 {
            agg.add_repeated(&base, 2, 0);
            agg.add_repeated(&edited, 2, 0);
        }
        let dv = agg.finalize(3840, 2160, None, true, false, false).unwrap();
        let cad = dv.metadata_cadence.unwrap();
        assert_eq!((cad.frame_pairs, cad.changed_pairs), (11, 5));
        assert_eq!(cad.cadence, "per-frame");
    }

    #[test]
    fn cadence_absent_without_consecutive_tracking_or_pairs() {
        // Untracked folds (the sampled default's scattered frames): no verdict,
        // never a guess — even though these two frames happen to differ.
        let mut agg = DvAggregate::default();
        agg.add(&real_rpu());
        agg.add(&edited_rpu());
        let dv = agg.finalize(3840, 2160, None, false, false, false).unwrap();
        assert!(dv.metadata_cadence.is_none());
        // A single tracked RPU has no pair to compare.
        let mut agg = DvAggregate::default();
        agg.track_consecutive();
        agg.add(&real_rpu());
        let dv = agg.finalize(3840, 2160, None, true, false, false).unwrap();
        assert!(dv.metadata_cadence.is_none());
    }

    /// A `DolbyVision` in whatever compat state a test needs, built the way the
    /// production paths build one so the field set stays in step.
    fn dv_stub(profile: &str, ccid: Option<u8>, source: Option<CompatSource>) -> DolbyVision {
        let cfg = DvConfig {
            profile: profile_major(profile).unwrap_or(8),
            level: None,
            bl_present: true,
            el_present: false,
            rpu_present: true,
            bl_compatibility_id: ccid,
        };
        let mut d = container_only(&cfg, false);
        d.profile = profile.to_string();
        d.bl_compatibility_id = ccid;
        d.compatibility = ccid.and_then(ccid::compatibility_label).map(str::to_string);
        d.compat_source = source;
        d
    }

    /// The label is the only place the profile number survives on the model,
    /// so the two consumers of the HDR10-base gate depend on reading it back.
    #[test]
    fn profile_major_reads_back_every_label_shape() {
        assert_eq!(profile_major("8.1"), Some(8));
        assert_eq!(profile_major("10.4"), Some(10));
        assert_eq!(profile_major("20.0"), Some(20));
        assert_eq!(profile_major("7.6 (FEL)"), Some(7));
        assert_eq!(profile_major("4.2 (MEL)"), Some(4));
        // The bare forms `dv_profile_label` can still emit.
        assert_eq!(profile_major("10"), Some(10));
        assert_eq!(profile_major("20"), Some(20));
        assert_eq!(profile_major(""), None);
    }

    /// The withdrawn-pairing flag reaches the model from every path that can
    /// resolve a compatibility id.
    #[test]
    fn deprecated_combination_reaches_the_model_from_every_path() {
        let cfg = |ccid| DvConfig {
            profile: 8,
            level: None,
            bl_present: true,
            el_present: false,
            rpu_present: true,
            bl_compatibility_id: Some(ccid),
        };
        assert!(container_only(&cfg(5), false).deprecated_combination, "declared 8.5");
        assert!(container_only(&cfg(3), false).deprecated_combination, "declared 8.3");
        assert!(!container_only(&cfg(1), false).deprecated_combination, "8.1 is current");
        // The inferred rung cannot produce one: `profile_ccid` admits only
        // 1, 2 and 4 for Profile 8, so no withdrawn pairing is inferable.
        let mut dv = dv_stub("8.1", None, Some(CompatSource::Assumed));
        fill_inferred_compat(
            &mut dv,
            &crate::model::ColorInfo {
                primaries: Some("BT.2020".to_string()),
                transfer: Some("HLG (ARIB STD-B67)".to_string()),
                matrix: Some("BT.2020 NCL".to_string()),
                range: Some("limited".to_string()),
            },
        );
        assert_eq!(dv.bl_compatibility_id, Some(4));
        assert!(!dv.deprecated_combination);
    }

    /// The reshaping flag's two conditions, including the clause the corpus
    /// cannot reach: it fires on an *inferred* CCID 0, unlike the colour fill.
    /// The spec footnote keys on precisely that case — a bare Profile 10
    /// signalling matrix 15 — so firing there applies the footnote literally
    /// rather than extrapolating from it.
    #[test]
    fn pq_reshaping_follows_the_resolved_id_on_any_rung() {
        for source in [CompatSource::Declared, CompatSource::Spec, CompatSource::Inferred] {
            let mut dv = dv_stub("5.0", Some(0), Some(source));
            flag_pq_reshaping(&mut dv);
            assert!(dv.pq_reshaping, "CCID 0 via {source:?}");
        }
        // Every other base layer is signalled as it is encoded.
        for ccid in [1u8, 2, 4, 6] {
            let mut dv = dv_stub("8.1", Some(ccid), Some(CompatSource::Declared));
            flag_pq_reshaping(&mut dv);
            assert!(!dv.pq_reshaping, "CCID {ccid}");
        }
        // An unresolved id asserts nothing.
        let mut dv = dv_stub("8.1", None, Some(CompatSource::Assumed));
        flag_pq_reshaping(&mut dv);
        assert!(!dv.pq_reshaping);
    }

    /// A CICP code the source signalled but this build cannot name leaves
    /// `ColorInfo` empty, exactly like a field nothing signalled. The fill must
    /// tell them apart, or it overwrites a real signal and then claims via
    /// `Spec` that nothing was signalled. The corpus reaches this: the ProRes
    /// frame header carries matrix 6, which no shared table names.
    #[test]
    fn derived_colour_never_overwrites_an_unnamed_code() {
        use crate::model::{ColorInfo, ColorSource, ColorSources};
        let dv = dv_stub("9.2", Some(2), Some(CompatSource::Spec));
        // Primaries and transfer were never signalled; the matrix carried a
        // code with no name (CICP 6, BT.601 — a plausible SDR base-layer tag).
        let mut color = ColorInfo::default();
        let mut sources =
            ColorSources { matrix: Some(ColorSource::UnnamedCode), ..Default::default() };
        fill_derived_color(&mut color, &mut sources, &dv);

        assert_eq!(color.primaries.as_deref(), Some("BT.709"), "genuinely absent, so filled");
        assert_eq!(color.transfer.as_deref(), Some("BT.709"));
        assert_eq!(sources.primaries, Some(ColorSource::Spec));
        assert_eq!(
            color.matrix, None,
            "a signalled code must not be replaced by the profile's default"
        );
        assert_eq!(
            sources.matrix,
            Some(ColorSource::UnnamedCode),
            "and must not be relabelled as unsignalled"
        );
    }

    /// The fill describes a base layer, so a track without one gets nothing —
    /// the enhancement-layer case, where profile 4's own VUI is byte-identical
    /// to a profile 5 base layer and would read as one in isolation.
    #[test]
    fn derived_colour_needs_a_base_layer() {
        let mut dv = dv_stub("4.2", Some(2), Some(CompatSource::Spec));
        dv.bl_present = false;
        let mut color = crate::model::ColorInfo::default();
        let mut sources = crate::model::ColorSources::default();
        fill_derived_color(&mut color, &mut sources, &dv);
        assert_eq!(color.primaries, None, "no base layer, no base-layer colour");

        dv.bl_present = true;
        fill_derived_color(&mut color, &mut sources, &dv);
        assert_eq!(color.primaries.as_deref(), Some("BT.709"));
        assert_eq!(color.range.as_deref(), Some("limited"));
    }

    /// The colour fill's circularity gate, from the other side: an inferred id
    /// must never back-fill the colour description it was inferred from, even
    /// though the reshaping flag above happily rides the same id.
    #[test]
    fn derived_colour_declines_an_inferred_id() {
        let filled = |source| {
            let mut dv = dv_stub("5.0", Some(0), Some(source));
            dv.profile = "5.0".to_string();
            let mut color = crate::model::ColorInfo {
                range: Some("full".to_string()),
                ..Default::default()
            };
            let mut sources = crate::model::ColorSources {
                range: Some(crate::model::ColorSource::Stream),
                ..Default::default()
            };
            fill_derived_color(&mut color, &mut sources, &dv);
            (color, sources)
        };
        // Declared and spec fill; the range the stream signalled is untouched.
        for source in [CompatSource::Declared, CompatSource::Spec] {
            let (color, sources) = filled(source);
            assert_eq!(color.primaries.as_deref(), Some("BT.2020"), "{source:?}");
            assert_eq!(color.matrix.as_deref(), Some(crate::container::IPT_PQ_C2), "{source:?}");
            assert_eq!(sources.primaries, Some(crate::model::ColorSource::Spec));
            assert_eq!(sources.range, Some(crate::model::ColorSource::Stream));
        }
        // Inferred does not.
        let (color, sources) = filled(CompatSource::Inferred);
        assert_eq!(color.primaries, None);
        assert_eq!(color.transfer, None);
        assert_eq!(color.matrix, None);
        assert_eq!(sources.primaries, None);
        assert_eq!(color.range.as_deref(), Some("full"));
    }

    /// Every rung, and the one profile that reaches `assumed`. The assumed rung
    /// must leave the raw id empty: it is a display convention, not a value the
    /// stream carries.
    #[test]
    fn compat_resolution_rungs_follow_the_evidence() {
        use CompatSource::{Assumed, Declared, Spec};
        assert_eq!(resolve_compat(8, Some(4)), (Some(4), Some(Declared)));
        assert_eq!(resolve_compat(5, Some(0)), (Some(0), Some(Declared)));
        // Spec-fixed profiles resolve with no stream evidence at all.
        assert_eq!(resolve_compat(4, None), (Some(2), Some(Spec)));
        assert_eq!(resolve_compat(5, None), (Some(0), Some(Spec)));
        assert_eq!(resolve_compat(7, None), (Some(6), Some(Spec)));
        assert_eq!(resolve_compat(9, None), (Some(2), Some(Spec)));
        // Profile 8 is the only convention default, and it fills no id.
        assert_eq!(resolve_compat(8, None), (None, Some(Assumed)));
        // Profiles 10 and 20 admit several ids and have no convention, so an
        // unresolved one claims no provenance either.
        assert_eq!(resolve_compat(10, None), (None, None));
        assert_eq!(resolve_compat(20, None), (None, None));
        assert_eq!(resolve_compat(11, None), (None, None));
    }

    /// The inferred rung relabels and fills together, and never overwrites an
    /// id an earlier rung already resolved.
    #[test]
    fn inferred_compat_fills_only_an_unresolved_id() {
        let hdr10 = crate::model::ColorInfo {
            primaries: Some("BT.2020".to_string()),
            transfer: Some("PQ (SMPTE ST 2084)".to_string()),
            matrix: Some("BT.2020 NCL".to_string()),
            range: Some("limited".to_string()),
        };
        let hlg = crate::model::ColorInfo {
            transfer: Some("HLG (ARIB STD-B67)".to_string()),
            ..hdr10.clone()
        };

        // A bare Profile 10 resolves and relabels.
        let mut dv = dv_stub("10", None, None);
        fill_inferred_compat(&mut dv, &hdr10);
        assert_eq!(dv.profile, "10.1");
        assert_eq!(dv.bl_compatibility_id, Some(1));
        assert_eq!(dv.compatibility.as_deref(), Some("HDR10-compatible"));
        assert_eq!(dv.compat_source, Some(CompatSource::Inferred));

        // A Profile 8 sitting on the assumed convention is corrected by its own
        // base layer: an HLG base is 8.4, never 8.1.
        let mut dv = dv_stub("8.1", None, Some(CompatSource::Assumed));
        fill_inferred_compat(&mut dv, &hlg);
        assert_eq!(dv.profile, "8.4");
        assert_eq!(dv.bl_compatibility_id, Some(4));
        assert_eq!(dv.compat_source, Some(CompatSource::Inferred));

        // A declared id is never second-guessed, however the base layer reads.
        let mut dv = dv_stub("8.1", Some(1), Some(CompatSource::Declared));
        fill_inferred_compat(&mut dv, &hlg);
        assert_eq!(dv.profile, "8.1");
        assert_eq!(dv.bl_compatibility_id, Some(1));
        assert_eq!(dv.compat_source, Some(CompatSource::Declared));

        // An ambiguous signal changes nothing.
        let mut dv = dv_stub("8.1", None, Some(CompatSource::Assumed));
        fill_inferred_compat(&mut dv, &crate::model::ColorInfo::default());
        assert_eq!(dv.profile, "8.1");
        assert_eq!(dv.bl_compatibility_id, None);
        assert_eq!(dv.compat_source, Some(CompatSource::Assumed));
    }

    #[test]
    fn merged_targets_keep_the_combined_provenance_shape() {
        // A 100-nit target from both L2 and L8, a 600-nit L2-only value, and an
        // unread 300-nit L10 definition: [L2/L8], [L2], [L8], sorted by nits.
        let l2 = BTreeSet::from([100u32, 600]);
        let l8 = BTreeSet::from([1u8]); // predefined 100-nit target
        let l10 = BTreeMap::from([(255u8, 300u32)]);
        let targets = merge_trim_targets(&l2, &l8, &l10);
        let shape: Vec<(u32, &[u8])> =
            targets.iter().map(|t| (t.nits, t.levels.as_slice())).collect();
        assert_eq!(
            shape,
            vec![(100, &[2u8, 8][..]), (300, &[8u8][..]), (600, &[2u8][..])]
        );
    }
}
