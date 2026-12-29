//! Zero-copy, zero-heap direct execution of OpenType `GSUB`/`GPOS` lookups
//! against `LYTX` v2 baked metadata and `LookupList` bytes.

use super::coverage::{ClassDef, Coverage};
use super::gpos::SecondGlyph;
use super::{context, gpos, gsub};
use crate::ot::apply::{ApplyContext, WouldApplyContext};
use crate::set_digest::SetDigest;
use crate::GlyphInfo;
use read_fonts::tables::{
    gpos::{CursivePos, MarkBasePos, MarkLigPos, MarkMarkPos, PairPos, SinglePos},
    gsub::{
        AlternateSubst, LigatureSubst, MultipleSubst, ReverseChainSingleSubst, SingleSubst,
    },
    layout::{ChainedSequenceContext, CoverageTable, SequenceContext},
    lytx::{BakedCoverage, BakedLookup, BakedSubtable, BakedSubtableAux, Lytx, LYTX_NO_INDEX},
};
use read_fonts::{FontData, FontRead, ReadError};

/// Prepares the glyph-info class cache for a baked lookup's hot subtable.
#[inline]
pub(crate) fn baked_cache_enter(baked: BakedLookup, ctx: &mut ApplyContext) -> bool {
    if !baked.uses_class_cache() || !ctx.buffer.try_allocate_var(GlyphInfo::SYLLABLE_VAR) {
        return false;
    }
    for info in ctx.buffer.info_slice_mut() {
        info.set_syllable(255);
    }
    ctx.new_syllables = Some(255);
    true
}

/// Releases the glyph-info class cache for a baked lookup.
#[inline]
pub(crate) fn baked_cache_leave(baked: BakedLookup, ctx: &mut ApplyContext) {
    if baked.uses_class_cache() {
        ctx.new_syllables = None;
        ctx.buffer.deallocate_var(GlyphInfo::SYLLABLE_VAR);
    }
}

#[derive(Clone, Copy)]
enum BakedPrimaryCoverage<'a> {
    Flat(BakedCoverage<'a>),
    Raw(Coverage<'a>),
}

impl<'a> BakedPrimaryCoverage<'a> {
    #[inline(always)]
    fn get(&self, glyph: u32) -> Option<u32> {
        match self {
            Self::Flat(flat) => flat.get(glyph),
            Self::Raw(raw) => raw.get(glyph),
        }
    }
}

enum BakedSingleKind<'a> {
    SingleSubst1(gsub::SingleSubst1),
    SingleSubst2(gsub::SingleSubst2<'a>),
    MultipleSubst1(gsub::MultipleSubst1<'a>),
    AlternateSubst1(gsub::AlternateSubst1<'a>),
    LigatureSubst1(gsub::LigatureSubst1<'a>),
    ReverseChainSubst1(gsub::ReverseChainSubst1<'a>),
    SinglePos1(gpos::SinglePos1<'a>),
    SinglePos2(gpos::SinglePos2<'a>),
    PairPos1(gpos::PairPos1<'a>),
    PairPos2(gpos::PairPos2<'a>),
    PairKern1(gpos::PairKern1<'a>),
    PairKern2(gpos::PairKern2<'a>),
    CursivePos1(gpos::CursivePos1<'a>),
    MarkBasePos1(gpos::MarkBasePos1<'a>),
    MarkLigPos1(gpos::MarkLigPos1<'a>),
    MarkMarkPos1(gpos::MarkMarkPos1<'a>),
    ChainContext1(context::ChainContext1<'a>),
    ChainContext2(context::ChainContext2<'a>),
    ChainContext3(context::ChainContext3<'a>),
}

/// Stack-allocated zero-heap parsed view of a single subtable, built once per
/// lookup pass so hot lookups (`1..=16` subtables: `PairKern2`, `PairPos1+2`,
/// `ChainContext2`, `MarkBasePos1`, etc.) pay zero per-glyph table parsing.
pub(crate) struct BakedSingleSubtable<'a> {
    digest: [u64; 3],
    coverage: BakedPrimaryCoverage<'a>,
    kind: BakedSingleKind<'a>,
}

impl<'a> BakedSingleSubtable<'a> {
    /// Parses a single-subtable lookup's subtable onto the stack (zero heap).
    #[inline]
    pub(crate) fn from_lookup(
        lytx: Lytx<'a>,
        list_data: FontData<'a>,
        is_subst: bool,
        baked: BakedLookup,
    ) -> Option<Self> {
        if baked.subtable_count != 1 {
            return None;
        }
        Self::from_index(lytx, list_data, is_subst, baked.subtable_start)
    }

    /// Parses one subtable by global index onto the stack (zero heap).
    #[inline]
    pub(crate) fn from_index(
        lytx: Lytx<'a>,
        list_data: FontData<'a>,
        is_subst: bool,
        sub_idx: u32,
    ) -> Option<Self> {
        let sub = lytx.subtable(is_subst, sub_idx)?;
        let aux = lytx.subtable_aux(is_subst, sub_idx)?;
        Self::parse(lytx, list_data, is_subst, sub, aux)
    }

    #[inline(always)]
    pub(crate) fn may_have(&self, glyph: u32) -> bool {
        SetDigest::may_have_masks(self.digest, glyph)
    }

    #[inline(always)]
    pub(crate) fn apply_sharing(
        &self,
        ctx: &mut ApplyContext,
        second: &mut SecondGlyph,
    ) -> Option<()> {
        let glyph = ctx.buffer.cur(0)?.glyph_id;
        let index = self.coverage.get(glyph)?;
        match &self.kind {
            BakedSingleKind::PairPos1(t) => t.apply(ctx, index, second),
            BakedSingleKind::PairPos2(t) => t.apply(ctx, index, second),
            BakedSingleKind::PairKern1(t) => t.apply(ctx, index, second),
            BakedSingleKind::PairKern2(t) => t.apply(ctx, index, second),
            _ => None,
        }
    }

    fn parse(
        lytx: Lytx<'a>,
        list_data: FontData<'a>,
        is_subst: bool,
        sub: BakedSubtable,
        aux: BakedSubtableAux,
    ) -> Option<Self> {
        let data = list_data.split_off(sub.resolved_offset as usize)?;
        let flat_cov = if aux.primary_cov_idx != LYTX_NO_INDEX {
            lytx.flat_coverage(aux.primary_cov_idx)
        } else {
            None
        };
        let make_cov = |fallback: Result<CoverageTable<'a>, ReadError>| -> Option<BakedPrimaryCoverage<'a>> {
            if let Some(flat) = flat_cov {
                Some(BakedPrimaryCoverage::Flat(flat))
            } else {
                Some(BakedPrimaryCoverage::Raw(Coverage::required(fallback)?))
            }
        };

        let (coverage, kind) = match (is_subst, sub.lookup_type) {
            (true, 1) => match SingleSubst::read(data).ok()? {
                SingleSubst::Format1(t) => (
                    make_cov(t.coverage())?,
                    BakedSingleKind::SingleSubst1(gsub::SingleSubst1::new(&t)?),
                ),
                SingleSubst::Format2(t) => (
                    make_cov(t.coverage())?,
                    BakedSingleKind::SingleSubst2(gsub::SingleSubst2::new(&t)?),
                ),
                SingleSubst::Format3(t) => (
                    make_cov(t.coverage())?,
                    BakedSingleKind::SingleSubst1(gsub::SingleSubst1::new_wide(&t)?),
                ),
                SingleSubst::Format4(t) => (
                    make_cov(t.coverage())?,
                    BakedSingleKind::SingleSubst2(gsub::SingleSubst2::new_wide(&t)?),
                ),
            },
            (true, 2) => match MultipleSubst::read(data).ok()? {
                MultipleSubst::Format1(t) => (
                    make_cov(t.coverage())?,
                    BakedSingleKind::MultipleSubst1(gsub::MultipleSubst1::new(&t)?),
                ),
                MultipleSubst::Format2(t) => (
                    make_cov(t.coverage())?,
                    BakedSingleKind::MultipleSubst1(gsub::MultipleSubst1::new_wide(&t)?),
                ),
            },
            (true, 3) => match AlternateSubst::read(data).ok()? {
                AlternateSubst::Format1(t) => (
                    make_cov(t.coverage())?,
                    BakedSingleKind::AlternateSubst1(gsub::AlternateSubst1::new(&t)?),
                ),
                AlternateSubst::Format2(t) => (
                    make_cov(t.coverage())?,
                    BakedSingleKind::AlternateSubst1(gsub::AlternateSubst1::new_wide(&t)?),
                ),
            },
            (true, 4) => match LigatureSubst::read(data).ok()? {
                LigatureSubst::Format1(t) => (
                    make_cov(t.coverage())?,
                    BakedSingleKind::LigatureSubst1(gsub::LigatureSubst1::new_baked(
                        &t,
                        read_ligature_seconds(lytx, aux),
                    )),
                ),
                LigatureSubst::Format2(t) => (
                    make_cov(t.coverage())?,
                    BakedSingleKind::LigatureSubst1(gsub::LigatureSubst1::new_wide_baked(
                        &t,
                        read_ligature_seconds(lytx, aux),
                    )),
                ),
            },
            (true, 8) => match ReverseChainSingleSubst::read(data).ok()? {
                ReverseChainSingleSubst::Format1(t) => (
                    make_cov(t.coverage())?,
                    BakedSingleKind::ReverseChainSubst1(gsub::ReverseChainSubst1::new_baked(&t)?),
                ),
                ReverseChainSingleSubst::Format2(t) => (
                    make_cov(t.coverage())?,
                    BakedSingleKind::ReverseChainSubst1(gsub::ReverseChainSubst1::new_wide_baked(
                        &t,
                    )?),
                ),
            },
            (false, 1) => match SinglePos::read(data).ok()? {
                SinglePos::Format1(t) => (
                    make_cov(t.coverage())?,
                    BakedSingleKind::SinglePos1(gpos::SinglePos1::new(&t)?),
                ),
                SinglePos::Format2(t) => (
                    make_cov(t.coverage())?,
                    BakedSingleKind::SinglePos2(gpos::SinglePos2::new(&t)?),
                ),
                SinglePos::Format3(t) => (
                    make_cov(t.coverage())?,
                    BakedSingleKind::SinglePos1(gpos::SinglePos1::new_wide(&t)?),
                ),
                SinglePos::Format4(t) => (
                    make_cov(t.coverage())?,
                    BakedSingleKind::SinglePos2(gpos::SinglePos2::new_wide(&t)?),
                ),
            },
            (false, 2) => match PairPos::read(data).ok()? {
                PairPos::Format1(t) => {
                    let cov = make_cov(t.coverage())?;
                    let digests = read_pair_set_digests(lytx, aux);
                    let kind = if let Some(kern) = gpos::PairKern1::new_baked(&t, digests) {
                        BakedSingleKind::PairKern1(kern)
                    } else {
                        BakedSingleKind::PairPos1(gpos::PairPos1::new_baked(&t, digests))
                    };
                    (cov, kind)
                }
                PairPos::Format2(t) => {
                    let cov = make_cov(t.coverage())?;
                    let b1 = baked_class(lytx, aux.class_def_0);
                    let b2 = baked_class(lytx, aux.class_def_1);
                    let pairs = gpos::ClassPairs::new(&t, b1, b2);
                    let kind = if let Some(kern) = gpos::PairKern2::new_baked(&pairs) {
                        BakedSingleKind::PairKern2(kern)
                    } else {
                        BakedSingleKind::PairPos2(gpos::PairPos2::new_baked(&pairs)?)
                    };
                    (cov, kind)
                }
                PairPos::Format3(t) => (
                    make_cov(t.coverage())?,
                    BakedSingleKind::PairPos1(gpos::PairPos1::new_wide_baked(
                        &t,
                        read_pair_set_digests(lytx, aux),
                    )),
                ),
                PairPos::Format4(t) => {
                    let cov = make_cov(t.coverage())?;
                    let b1 = baked_class(lytx, aux.class_def_0);
                    let b2 = baked_class(lytx, aux.class_def_1);
                    let pairs = gpos::ClassPairs::new_wide(&t, b1, b2);
                    let kind = if let Some(kern) = gpos::PairKern2::new_baked(&pairs) {
                        BakedSingleKind::PairKern2(kern)
                    } else {
                        BakedSingleKind::PairPos2(gpos::PairPos2::new_baked(&pairs)?)
                    };
                    (cov, kind)
                }
            },
            (false, 3) => match CursivePos::read(data).ok()? {
                CursivePos::Format1(t) => (
                    make_cov(t.coverage())?,
                    BakedSingleKind::CursivePos1(gpos::CursivePos1::new(&t)?),
                ),
                CursivePos::Format2(t) => (
                    make_cov(t.coverage())?,
                    BakedSingleKind::CursivePos1(gpos::CursivePos1::new_wide(&t)?),
                ),
            },
            (false, 4) => match MarkBasePos::read(data).ok()? {
                MarkBasePos::Format1(t) => (
                    make_cov(t.mark_coverage())?,
                    BakedSingleKind::MarkBasePos1(gpos::MarkBasePos1::new(&t)?),
                ),
                MarkBasePos::Format2(t) => (
                    make_cov(t.mark_coverage())?,
                    BakedSingleKind::MarkBasePos1(gpos::MarkBasePos1::new_wide(&t)?),
                ),
            },
            (false, 5) => match MarkLigPos::read(data).ok()? {
                MarkLigPos::Format1(t) => (
                    make_cov(t.mark_coverage())?,
                    BakedSingleKind::MarkLigPos1(gpos::MarkLigPos1::new(&t)?),
                ),
                MarkLigPos::Format2(t) => (
                    make_cov(t.mark_coverage())?,
                    BakedSingleKind::MarkLigPos1(gpos::MarkLigPos1::new_wide(&t)?),
                ),
            },
            (false, 6) => match MarkMarkPos::read(data).ok()? {
                MarkMarkPos::Format1(t) => (
                    make_cov(t.mark1_coverage())?,
                    BakedSingleKind::MarkMarkPos1(gpos::MarkMarkPos1::new(&t)?),
                ),
                MarkMarkPos::Format2(t) => (
                    make_cov(t.mark1_coverage())?,
                    BakedSingleKind::MarkMarkPos1(gpos::MarkMarkPos1::new_wide(&t)?),
                ),
            },
            (true, 5) | (false, 7) => match SequenceContext::read(data).ok()? {
                SequenceContext::Format1(t) => (
                    make_cov(t.coverage())?,
                    BakedSingleKind::ChainContext1(context::ChainContext1::from_plain(&t)?),
                ),
                SequenceContext::Format2(t) => (
                    make_cov(t.coverage())?,
                    BakedSingleKind::ChainContext2(context::ChainContext2::from_plain_baked(
                        &t,
                        baked_class(lytx, aux.class_def_1),
                        read_rule_set_digests(lytx, aux),
                    )),
                ),
                SequenceContext::Format3(t) => (
                    make_cov(t.coverages().get(0))?,
                    BakedSingleKind::ChainContext3(context::ChainContext3::from_plain_baked(&t)),
                ),
                SequenceContext::Format4(t) => (
                    make_cov(t.coverage())?,
                    BakedSingleKind::ChainContext1(context::ChainContext1::from_plain_wide(&t)?),
                ),
                SequenceContext::Format5(t) => (
                    make_cov(t.coverage())?,
                    BakedSingleKind::ChainContext2(context::ChainContext2::from_plain_wide_baked(
                        &t,
                        baked_class(lytx, aux.class_def_1),
                        read_rule_set_digests(lytx, aux),
                    )),
                ),
                SequenceContext::Format6(t) => (
                    make_cov(t.coverages().get(0))?,
                    BakedSingleKind::ChainContext3(context::ChainContext3::from_plain_wide_baked(
                        &t,
                    )),
                ),
            },
            (true, 6) | (false, 8) => match ChainedSequenceContext::read(data).ok()? {
                ChainedSequenceContext::Format1(t) => (
                    make_cov(t.coverage())?,
                    BakedSingleKind::ChainContext1(context::ChainContext1::new(&t)?),
                ),
                ChainedSequenceContext::Format2(t) => (
                    make_cov(t.coverage())?,
                    BakedSingleKind::ChainContext2(context::ChainContext2::new_baked(
                        &t,
                        baked_class(lytx, aux.class_def_0),
                        baked_class(lytx, aux.class_def_1),
                        baked_class(lytx, aux.class_def_2),
                        read_rule_set_digests(lytx, aux),
                    )),
                ),
                ChainedSequenceContext::Format3(t) => (
                    make_cov(t.input_coverages().get(0))?,
                    BakedSingleKind::ChainContext3(context::ChainContext3::new_baked(&t)),
                ),
                ChainedSequenceContext::Format4(t) => (
                    make_cov(t.coverage())?,
                    BakedSingleKind::ChainContext1(context::ChainContext1::new_wide(&t)?),
                ),
                ChainedSequenceContext::Format5(t) => (
                    make_cov(t.coverage())?,
                    BakedSingleKind::ChainContext2(context::ChainContext2::new_wide_baked(
                        &t,
                        baked_class(lytx, aux.class_def_0),
                        baked_class(lytx, aux.class_def_1),
                        baked_class(lytx, aux.class_def_2),
                        read_rule_set_digests(lytx, aux),
                    )),
                ),
            },
            _ => return None,
        };
        Some(Self {
            digest: sub.digest,
            coverage,
            kind,
        })
    }

    #[inline(always)]
    pub(crate) fn apply(&self, ctx: &mut ApplyContext, use_class_cache: bool) -> Option<()> {
        let glyph = ctx.buffer.cur(0)?.glyph_id;
        let index = self.coverage.get(glyph)?;
        match &self.kind {
            BakedSingleKind::SingleSubst1(t) => t.apply(ctx, index),
            BakedSingleKind::SingleSubst2(t) => t.apply(ctx, index),
            BakedSingleKind::MultipleSubst1(t) => t.apply(ctx, index),
            BakedSingleKind::AlternateSubst1(t) => t.apply(ctx, index),
            BakedSingleKind::LigatureSubst1(t) => t.apply(ctx, index),
            BakedSingleKind::ReverseChainSubst1(t) => t.apply(ctx, index),
            BakedSingleKind::SinglePos1(t) => t.apply(ctx, index),
            BakedSingleKind::SinglePos2(t) => t.apply(ctx, index),
            BakedSingleKind::PairPos1(t) => t.apply(ctx, index, &mut SecondGlyph::Unknown),
            BakedSingleKind::PairPos2(t) => t.apply(ctx, index, &mut SecondGlyph::Unknown),
            BakedSingleKind::PairKern1(t) => t.apply(ctx, index, &mut SecondGlyph::Unknown),
            BakedSingleKind::PairKern2(t) => t.apply(ctx, index, &mut SecondGlyph::Unknown),
            BakedSingleKind::CursivePos1(t) => t.apply(ctx, index),
            BakedSingleKind::MarkBasePos1(t) => t.apply(ctx, index),
            BakedSingleKind::MarkLigPos1(t) => t.apply(ctx, index),
            BakedSingleKind::MarkMarkPos1(t) => t.apply(ctx, index),
            BakedSingleKind::ChainContext1(t) => t.apply(ctx, index),
            BakedSingleKind::ChainContext2(t) => t.apply(ctx, index, use_class_cache),
            BakedSingleKind::ChainContext3(t) => t.apply(ctx, index),
        }
    }
}

/// Applies a small stack-hoisted slice of baked subtables (zero heap).
#[inline]
pub(crate) fn apply_baked_stack_slice(
    subs: &[Option<BakedSingleSubtable<'_>>],
    all_share_second_glyph: bool,
    hot_subtable: i32,
    ctx: &mut ApplyContext,
    use_hot_subtable_cache: bool,
) -> Option<()> {
    let glyph = ctx.buffer.cur(0)?.glyph_id;
    if all_share_second_glyph {
        let mut second = SecondGlyph::Unknown;
        for entry in subs {
            let Some(sub) = entry else { continue };
            if !sub.may_have(glyph) {
                continue;
            }
            if sub.apply_sharing(ctx, &mut second).is_some() {
                return Some(());
            }
        }
        return None;
    }
    for (pos, entry) in subs.iter().enumerate() {
        let Some(sub) = entry else { continue };
        if !sub.may_have(glyph) {
            continue;
        }
        let is_cached = use_hot_subtable_cache && hot_subtable == pos as i32;
        if sub.apply(ctx, is_cached).is_some() {
            return Some(());
        }
        if !ctx.buffer.successful {
            return None;
        }
    }
    None
}

/// Applies a baked `LYTX` v2 lookup at the current buffer position with zero heap allocations.
#[inline]
pub(crate) fn apply_baked_lookup(
    lytx: Lytx<'_>,
    list_data: FontData<'_>,
    is_subst: bool,
    baked: BakedLookup,
    ctx: &mut ApplyContext,
    use_hot_subtable_cache: bool,
) -> Option<()> {
    let glyph = ctx.buffer.cur(0)?.glyph_id;
    let count = usize::from(baked.subtable_count);
    if count == 0 {
        return None;
    }

    if count == 1 {
        let sub_idx = baked.subtable_start;
        let sub = lytx.subtable(is_subst, sub_idx)?;
        let aux = lytx.subtable_aux(is_subst, sub_idx)?;
        let is_cached = use_hot_subtable_cache && baked.hot_subtable == 0;
        return apply_baked_subtable(
            lytx,
            list_data,
            is_subst,
            sub,
            aux,
            ctx,
            glyph,
            is_cached,
            None,
        );
    }

    if baked.all_share_second_glyph() {
        let mut second = SecondGlyph::Unknown;
        for pos in 0..count {
            let sub_idx = baked.subtable_start + pos as u32;
            let Some(sub) = lytx.subtable(is_subst, sub_idx) else {
                continue;
            };
            if !SetDigest::may_have_masks(sub.digest, glyph) {
                continue;
            }
            let Some(aux) = lytx.subtable_aux(is_subst, sub_idx) else {
                continue;
            };
            if apply_baked_subtable(
                lytx,
                list_data,
                is_subst,
                sub,
                aux,
                ctx,
                glyph,
                false,
                Some(&mut second),
            )
            .is_some()
            {
                return Some(());
            }
        }
        return None;
    }

    let hot = baked.hot_subtable;
    for pos in 0..count {
        let sub_idx = baked.subtable_start + pos as u32;
        let Some(sub) = lytx.subtable(is_subst, sub_idx) else {
            continue;
        };
        if !SetDigest::may_have_masks(sub.digest, glyph) {
            continue;
        }
        let Some(aux) = lytx.subtable_aux(is_subst, sub_idx) else {
            continue;
        };
        let is_cached = use_hot_subtable_cache && hot == pos as i32;
        if apply_baked_subtable(
            lytx,
            list_data,
            is_subst,
            sub,
            aux,
            ctx,
            glyph,
            is_cached,
            None,
        )
        .is_some()
        {
            return Some(());
        }
        if !ctx.buffer.successful {
            return None;
        }
    }
    None
}

#[inline(always)]
fn baked_class<'a>(lytx: Lytx<'a>, idx: u16) -> Option<ClassDef<'a>> {
    if idx == LYTX_NO_INDEX {
        None
    } else {
        lytx.class_def_by_index(idx).map(ClassDef::from_baked)
    }
}

#[inline(always)]
fn read_ligature_seconds(lytx: Lytx<'_>, aux: BakedSubtableAux) -> SetDigest {
    if aux.payload_count == 1 {
        if let Some(b) = lytx.subtable_aux_payload(aux.payload_offset, 24) {
            let masks = [
                u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
                u64::from_le_bytes([b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]]),
                u64::from_le_bytes([b[16], b[17], b[18], b[19], b[20], b[21], b[22], b[23]]),
            ];
            return SetDigest::from_masks(masks);
        }
    }
    SetDigest::full()
}

#[inline(always)]
fn read_pair_set_digests<'a>(lytx: Lytx<'a>, aux: BakedSubtableAux) -> &'a [u8] {
    let byte_len = (aux.payload_count as usize).saturating_mul(24);
    lytx.subtable_aux_payload(aux.payload_offset, byte_len)
        .unwrap_or(&[])
}

#[inline(always)]
fn read_rule_set_digests<'a>(lytx: Lytx<'a>, aux: BakedSubtableAux) -> &'a [u8] {
    let byte_len = (aux.payload_count as usize).saturating_mul(8);
    lytx.subtable_aux_payload(aux.payload_offset, byte_len)
        .unwrap_or(&[])
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_baked_subtable(
    lytx: Lytx<'_>,
    list_data: FontData<'_>,
    is_subst: bool,
    sub: BakedSubtable,
    aux: BakedSubtableAux,
    ctx: &mut ApplyContext,
    glyph: u32,
    use_class_cache: bool,
    shared_second: Option<&mut SecondGlyph>,
) -> Option<()> {
    // Fast O(1) flat primary coverage rejection BEFORE splitting/parsing the subtable!
    let prechecked = if aux.primary_cov_idx != LYTX_NO_INDEX {
        let flat = lytx.flat_coverage(aux.primary_cov_idx)?;
        Some(flat.get(glyph)?)
    } else {
        None
    };

    let data = list_data.split_off(sub.resolved_offset as usize)?;
    let resolve_cov = |fallback: Result<CoverageTable<'_>, ReadError>| -> Option<u32> {
        if let Some(idx) = prechecked {
            Some(idx)
        } else {
            Coverage::required(fallback)?.get(glyph)
        }
    };

    match (is_subst, sub.lookup_type) {
        (true, 1) => match SingleSubst::read(data).ok()? {
            SingleSubst::Format1(t) => {
                let index = resolve_cov(t.coverage())?;
                gsub::SingleSubst1::new(&t)?.apply(ctx, index)
            }
            SingleSubst::Format2(t) => {
                let index = resolve_cov(t.coverage())?;
                gsub::SingleSubst2::new(&t)?.apply(ctx, index)
            }
            SingleSubst::Format3(t) => {
                let index = resolve_cov(t.coverage())?;
                gsub::SingleSubst1::new_wide(&t)?.apply(ctx, index)
            }
            SingleSubst::Format4(t) => {
                let index = resolve_cov(t.coverage())?;
                gsub::SingleSubst2::new_wide(&t)?.apply(ctx, index)
            }
        },
        (true, 2) => match MultipleSubst::read(data).ok()? {
            MultipleSubst::Format1(t) => {
                let index = resolve_cov(t.coverage())?;
                gsub::MultipleSubst1::new(&t)?.apply(ctx, index)
            }
            MultipleSubst::Format2(t) => {
                let index = resolve_cov(t.coverage())?;
                gsub::MultipleSubst1::new_wide(&t)?.apply(ctx, index)
            }
        },
        (true, 3) => match AlternateSubst::read(data).ok()? {
            AlternateSubst::Format1(t) => {
                let index = resolve_cov(t.coverage())?;
                gsub::AlternateSubst1::new(&t)?.apply(ctx, index)
            }
            AlternateSubst::Format2(t) => {
                let index = resolve_cov(t.coverage())?;
                gsub::AlternateSubst1::new_wide(&t)?.apply(ctx, index)
            }
        },
        (true, 4) => match LigatureSubst::read(data).ok()? {
            LigatureSubst::Format1(t) => {
                let index = resolve_cov(t.coverage())?;
                let seconds = read_ligature_seconds(lytx, aux);
                gsub::LigatureSubst1::new_baked(&t, seconds).apply(ctx, index)
            }
            LigatureSubst::Format2(t) => {
                let index = resolve_cov(t.coverage())?;
                let seconds = read_ligature_seconds(lytx, aux);
                gsub::LigatureSubst1::new_wide_baked(&t, seconds).apply(ctx, index)
            }
        },
        (true, 8) => {
            if prechecked.is_none() && sub.subtable_format == 1 {
                let b = data.as_bytes();
                if b.len() >= 4 {
                    let cov_off = u16::from_be_bytes([b[2], b[3]]) as usize;
                    let cov_data = data.split_off(cov_off)?;
                    let index = Coverage::required(CoverageTable::read(cov_data))?.get(glyph)?;
                    let t = read_fonts::tables::gsub::ReverseChainSingleSubstFormat1::read(data)
                        .ok()?;
                    return gsub::ReverseChainSubst1::new_baked(&t)?.apply(ctx, index);
                }
            }
            match ReverseChainSingleSubst::read(data).ok()? {
                ReverseChainSingleSubst::Format1(t) => {
                    let index = resolve_cov(t.coverage())?;
                    gsub::ReverseChainSubst1::new_baked(&t)?.apply(ctx, index)
                }
                ReverseChainSingleSubst::Format2(t) => {
                    let index = resolve_cov(t.coverage())?;
                    gsub::ReverseChainSubst1::new_wide_baked(&t)?.apply(ctx, index)
                }
            }
        }
        (false, 1) => match SinglePos::read(data).ok()? {
            SinglePos::Format1(t) => {
                let index = resolve_cov(t.coverage())?;
                gpos::SinglePos1::new(&t)?.apply(ctx, index)
            }
            SinglePos::Format2(t) => {
                let index = resolve_cov(t.coverage())?;
                gpos::SinglePos2::new(&t)?.apply(ctx, index)
            }
            SinglePos::Format3(t) => {
                let index = resolve_cov(t.coverage())?;
                gpos::SinglePos1::new_wide(&t)?.apply(ctx, index)
            }
            SinglePos::Format4(t) => {
                let index = resolve_cov(t.coverage())?;
                gpos::SinglePos2::new_wide(&t)?.apply(ctx, index)
            }
        },
        (false, 2) => {
            let mut local_second = SecondGlyph::Unknown;
            let second = shared_second.unwrap_or(&mut local_second);
            match PairPos::read(data).ok()? {
                PairPos::Format1(t) => {
                    let index = resolve_cov(t.coverage())?;
                    let digests = read_pair_set_digests(lytx, aux);
                    if let Some(kern) = gpos::PairKern1::new_baked(&t, digests) {
                        kern.apply(ctx, index, second)
                    } else {
                        gpos::PairPos1::new_baked(&t, digests).apply(ctx, index, second)
                    }
                }
                PairPos::Format2(t) => {
                    let index = resolve_cov(t.coverage())?;
                    let b1 = baked_class(lytx, aux.class_def_0);
                    let b2 = baked_class(lytx, aux.class_def_1);
                    let pairs = gpos::ClassPairs::new(&t, b1, b2);
                    if let Some(kern) = gpos::PairKern2::new_baked(&pairs) {
                        kern.apply(ctx, index, second)
                    } else {
                        gpos::PairPos2::new_baked(&pairs)?.apply(ctx, index, second)
                    }
                }
                PairPos::Format3(t) => {
                    let index = resolve_cov(t.coverage())?;
                    let digests = read_pair_set_digests(lytx, aux);
                    gpos::PairPos1::new_wide_baked(&t, digests).apply(ctx, index, second)
                }
                PairPos::Format4(t) => {
                    let index = resolve_cov(t.coverage())?;
                    let b1 = baked_class(lytx, aux.class_def_0);
                    let b2 = baked_class(lytx, aux.class_def_1);
                    let pairs = gpos::ClassPairs::new_wide(&t, b1, b2);
                    if let Some(kern) = gpos::PairKern2::new_baked(&pairs) {
                        kern.apply(ctx, index, second)
                    } else {
                        gpos::PairPos2::new_baked(&pairs)?.apply(ctx, index, second)
                    }
                }
            }
        }
        (false, 3) => match CursivePos::read(data).ok()? {
            CursivePos::Format1(t) => {
                let index = resolve_cov(t.coverage())?;
                gpos::CursivePos1::new(&t)?.apply(ctx, index)
            }
            CursivePos::Format2(t) => {
                let index = resolve_cov(t.coverage())?;
                gpos::CursivePos1::new_wide(&t)?.apply(ctx, index)
            }
        },
        (false, 4) => match MarkBasePos::read(data).ok()? {
            MarkBasePos::Format1(t) => {
                let index = resolve_cov(t.mark_coverage())?;
                gpos::MarkBasePos1::new(&t)?.apply(ctx, index)
            }
            MarkBasePos::Format2(t) => {
                let index = resolve_cov(t.mark_coverage())?;
                gpos::MarkBasePos1::new_wide(&t)?.apply(ctx, index)
            }
        },
        (false, 5) => match MarkLigPos::read(data).ok()? {
            MarkLigPos::Format1(t) => {
                let index = resolve_cov(t.mark_coverage())?;
                gpos::MarkLigPos1::new(&t)?.apply(ctx, index)
            }
            MarkLigPos::Format2(t) => {
                let index = resolve_cov(t.mark_coverage())?;
                gpos::MarkLigPos1::new_wide(&t)?.apply(ctx, index)
            }
        },
        (false, 6) => match MarkMarkPos::read(data).ok()? {
            MarkMarkPos::Format1(t) => {
                let index = resolve_cov(t.mark1_coverage())?;
                gpos::MarkMarkPos1::new(&t)?.apply(ctx, index)
            }
            MarkMarkPos::Format2(t) => {
                let index = resolve_cov(t.mark1_coverage())?;
                gpos::MarkMarkPos1::new_wide(&t)?.apply(ctx, index)
            }
        },
        (true, 5) | (false, 7) => match SequenceContext::read(data).ok()? {
            SequenceContext::Format1(t) => {
                let index = resolve_cov(t.coverage())?;
                context::ChainContext1::from_plain(&t)?.apply(ctx, index)
            }
            SequenceContext::Format2(t) => {
                let index = resolve_cov(t.coverage())?;
                let bi = baked_class(lytx, aux.class_def_1);
                let digests = read_rule_set_digests(lytx, aux);
                context::ChainContext2::from_plain_baked(&t, bi, digests).apply(
                    ctx,
                    index,
                    use_class_cache,
                )
            }
            SequenceContext::Format3(t) => {
                let index = resolve_cov(t.coverages().get(0))?;
                context::ChainContext3::from_plain_baked(&t).apply(ctx, index)
            }
            SequenceContext::Format4(t) => {
                let index = resolve_cov(t.coverage())?;
                context::ChainContext1::from_plain_wide(&t)?.apply(ctx, index)
            }
            SequenceContext::Format5(t) => {
                let index = resolve_cov(t.coverage())?;
                let bi = baked_class(lytx, aux.class_def_1);
                let digests = read_rule_set_digests(lytx, aux);
                context::ChainContext2::from_plain_wide_baked(&t, bi, digests).apply(
                    ctx,
                    index,
                    use_class_cache,
                )
            }
            SequenceContext::Format6(t) => {
                let index = resolve_cov(t.coverages().get(0))?;
                context::ChainContext3::from_plain_wide_baked(&t).apply(ctx, index)
            }
        },
        (true, 6) | (false, 8) => {
            if prechecked.is_none() && sub.subtable_format == 3 {
                let b = data.as_bytes();
                if b.len() >= 4 {
                    let nb = u16::from_be_bytes([b[2], b[3]]) as usize;
                    let in_off_pos = 4 + nb * 2;
                    if b.len() >= in_off_pos + 4 {
                        let ni = u16::from_be_bytes([b[in_off_pos], b[in_off_pos + 1]]);
                        if ni == 0 {
                            return None;
                        }
                        let cov0_off =
                            u16::from_be_bytes([b[in_off_pos + 2], b[in_off_pos + 3]]) as usize;
                        let cov_data = data.split_off(cov0_off)?;
                        let index = Coverage::required(CoverageTable::read(cov_data))?.get(glyph)?;
                        let t =
                            read_fonts::tables::layout::ChainedSequenceContextFormat3::read(data)
                                .ok()?;
                        return context::ChainContext3::new_baked(&t).apply(ctx, index);
                    }
                }
            }
            match ChainedSequenceContext::read(data).ok()? {
                ChainedSequenceContext::Format1(t) => {
                    let index = resolve_cov(t.coverage())?;
                context::ChainContext1::new(&t)?.apply(ctx, index)
            }
            ChainedSequenceContext::Format2(t) => {
                let index = resolve_cov(t.coverage())?;
                let bb = baked_class(lytx, aux.class_def_0);
                let bi = baked_class(lytx, aux.class_def_1);
                let bl = baked_class(lytx, aux.class_def_2);
                let digests = read_rule_set_digests(lytx, aux);
                context::ChainContext2::new_baked(&t, bb, bi, bl, digests).apply(
                    ctx,
                    index,
                    use_class_cache,
                )
            }
            ChainedSequenceContext::Format3(t) => {
                let index = resolve_cov(t.input_coverages().get(0))?;
                context::ChainContext3::new_baked(&t).apply(ctx, index)
            }
            ChainedSequenceContext::Format4(t) => {
                let index = resolve_cov(t.coverage())?;
                context::ChainContext1::new_wide(&t)?.apply(ctx, index)
            }
            ChainedSequenceContext::Format5(t) => {
                let index = resolve_cov(t.coverage())?;
                let bb = baked_class(lytx, aux.class_def_0);
                let bi = baked_class(lytx, aux.class_def_1);
                let bl = baked_class(lytx, aux.class_def_2);
                let digests = read_rule_set_digests(lytx, aux);
                    context::ChainContext2::new_wide_baked(&t, bb, bi, bl, digests).apply(
                        ctx,
                        index,
                        use_class_cache,
                    )
                }
            }
        }
        _ => None,
    }
}

/// Evaluates `would_apply` for a baked `GSUB` lookup with zero heap allocations.
pub(crate) fn would_apply_baked(
    lytx: Lytx<'_>,
    list_data: FontData<'_>,
    baked: BakedLookup,
    ctx: &WouldApplyContext,
) -> Option<bool> {
    let glyph = ctx.glyphs[0].to_u32();
    let count = usize::from(baked.subtable_count);
    if !SetDigest::may_have_masks(baked.digest, glyph) || !ctx.charge(1 + count) {
        return Some(false);
    }
    for pos in 0..count {
        let sub_idx = baked.subtable_start + pos as u32;
        let Some(sub) = lytx.subtable(true, sub_idx) else {
            continue;
        };
        if !SetDigest::may_have_masks(sub.digest, glyph) {
            continue;
        }
        let Some(aux) = lytx.subtable_aux(true, sub_idx) else {
            continue;
        };
        let Some(data) = list_data.split_off(sub.resolved_offset as usize) else {
            continue;
        };
        let matched = match sub.lookup_type {
            1 => SingleSubst::read(data).ok().is_some_and(|t| {
                let cov = match t {
                    SingleSubst::Format1(t) => Coverage::new(t.coverage()),
                    SingleSubst::Format2(t) => Coverage::new(t.coverage()),
                    SingleSubst::Format3(t) => Coverage::new(t.coverage()),
                    SingleSubst::Format4(t) => Coverage::new(t.coverage()),
                };
                ctx.glyphs.len() == 1 && cov.covers(glyph)
            }),
            2 => MultipleSubst::read(data).ok().is_some_and(|t| {
                let cov = match t {
                    MultipleSubst::Format1(t) => Coverage::new(t.coverage()),
                    MultipleSubst::Format2(t) => Coverage::new(t.coverage()),
                };
                ctx.glyphs.len() == 1 && cov.covers(glyph)
            }),
            3 => AlternateSubst::read(data).ok().is_some_and(|t| {
                let cov = match t {
                    AlternateSubst::Format1(t) => Coverage::new(t.coverage()),
                    AlternateSubst::Format2(t) => Coverage::new(t.coverage()),
                };
                ctx.glyphs.len() == 1 && cov.covers(glyph)
            }),
            8 => ReverseChainSingleSubst::read(data).ok().is_some_and(|t| {
                let cov = match t {
                    ReverseChainSingleSubst::Format1(t) => Coverage::new(t.coverage()),
                    ReverseChainSingleSubst::Format2(t) => Coverage::new(t.coverage()),
                };
                ctx.glyphs.len() == 1 && cov.covers(glyph)
            }),
            4 => LigatureSubst::read(data).ok().is_some_and(|t| match t {
                LigatureSubst::Format1(t) => {
                    let cov = Coverage::new(t.coverage());
                    let seconds = read_ligature_seconds(lytx, aux);
                    gsub::LigatureSubst1::new_baked(&t, seconds).would_apply(ctx, &cov)
                }
                LigatureSubst::Format2(t) => {
                    let cov = Coverage::new(t.coverage());
                    let seconds = read_ligature_seconds(lytx, aux);
                    gsub::LigatureSubst1::new_wide_baked(&t, seconds).would_apply(ctx, &cov)
                }
            }),
            5 => SequenceContext::read(data).ok().is_some_and(|t| match t {
                SequenceContext::Format1(t) => {
                    let cov = Coverage::new(t.coverage());
                    context::ChainContext1::from_plain(&t)
                        .is_some_and(|c| c.would_apply(ctx, &cov))
                }
                SequenceContext::Format2(t) => {
                    let cov = Coverage::new(t.coverage());
                    let bi = baked_class(lytx, aux.class_def_1);
                    let digests = read_rule_set_digests(lytx, aux);
                    context::ChainContext2::from_plain_baked(&t, bi, digests).would_apply(ctx, &cov)
                }
                SequenceContext::Format3(t) => {
                    let cov = Coverage::new(t.coverages().get(0));
                    context::ChainContext3::from_plain_baked(&t).would_apply(ctx, &cov)
                }
                SequenceContext::Format4(t) => {
                    let cov = Coverage::new(t.coverage());
                    context::ChainContext1::from_plain_wide(&t)
                        .is_some_and(|c| c.would_apply(ctx, &cov))
                }
                SequenceContext::Format5(t) => {
                    let cov = Coverage::new(t.coverage());
                    let bi = baked_class(lytx, aux.class_def_1);
                    let digests = read_rule_set_digests(lytx, aux);
                    context::ChainContext2::from_plain_wide_baked(&t, bi, digests)
                        .would_apply(ctx, &cov)
                }
                SequenceContext::Format6(t) => {
                    let cov = Coverage::new(t.coverages().get(0));
                    context::ChainContext3::from_plain_wide_baked(&t).would_apply(ctx, &cov)
                }
            }),
            6 => ChainedSequenceContext::read(data)
                .ok()
                .is_some_and(|t| match t {
                    ChainedSequenceContext::Format1(t) => {
                        let cov = Coverage::new(t.coverage());
                        context::ChainContext1::new(&t).is_some_and(|c| c.would_apply(ctx, &cov))
                    }
                    ChainedSequenceContext::Format2(t) => {
                        let cov = Coverage::new(t.coverage());
                        let bb = baked_class(lytx, aux.class_def_0);
                        let bi = baked_class(lytx, aux.class_def_1);
                        let bl = baked_class(lytx, aux.class_def_2);
                        let digests = read_rule_set_digests(lytx, aux);
                        context::ChainContext2::new_baked(&t, bb, bi, bl, digests)
                            .would_apply(ctx, &cov)
                    }
                    ChainedSequenceContext::Format3(t) => {
                        let cov = Coverage::new(t.input_coverages().get(0));
                        context::ChainContext3::new_baked(&t).would_apply(ctx, &cov)
                    }
                    ChainedSequenceContext::Format4(t) => {
                        let cov = Coverage::new(t.coverage());
                        context::ChainContext1::new_wide(&t)
                            .is_some_and(|c| c.would_apply(ctx, &cov))
                    }
                    ChainedSequenceContext::Format5(t) => {
                        let cov = Coverage::new(t.coverage());
                        let bb = baked_class(lytx, aux.class_def_0);
                        let bi = baked_class(lytx, aux.class_def_1);
                        let bl = baked_class(lytx, aux.class_def_2);
                        let digests = read_rule_set_digests(lytx, aux);
                        context::ChainContext2::new_wide_baked(&t, bb, bi, bl, digests)
                            .would_apply(ctx, &cov)
                    }
                }),
            _ => false,
        };
        if matched {
            return Some(true);
        }
    }
    None
}
