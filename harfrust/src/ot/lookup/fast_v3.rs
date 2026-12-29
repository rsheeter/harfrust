//! Native little-endian zero-copy execution for `LYTX` v3 fast subtable descriptors.

use super::baked;
use super::coverage::ClassDef;
use super::gpos::{self, SecondGlyph};
use super::{context, gsub};
use crate::hint::Likely;
use crate::ot::apply::{
    apply_lookup, match_backtrack, match_input, match_lookahead, ApplyContext, WouldApplyContext,
};
use crate::ot::layout::MAX_NESTING_LEVEL;
use crate::set_digest::SetDigest;
use read_fonts::tables::gpos::ValueFormat;
use read_fonts::tables::layout::SequenceLookupRecord;
use read_fonts::tables::lytx::{
    BakedCoverage, BakedFastSubtable, BakedLookup, Lytx, FAST_KIND_CHAIN_CONTEXT2,
    FAST_KIND_CHAIN_CONTEXT3, FAST_KIND_FALLBACK, FAST_KIND_LIGATURE_SUBST1,
    FAST_KIND_MULTIPLE_SUBST1, FAST_KIND_PAIR_KERN1, FAST_KIND_PAIR_KERN2,
    FAST_KIND_REVERSE_CHAIN_SUBST1, FAST_KIND_SINGLE_POS1, FAST_KIND_SINGLE_POS2,
    FAST_KIND_SINGLE_SUBST1, FAST_KIND_SINGLE_SUBST2, LYTX_NO_INDEX,
};
use read_fonts::FontData;

#[inline(always)]
fn read_u16_le(bytes: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([bytes[off], bytes[off + 1]])
}

#[inline(always)]
fn read_i16_le(bytes: &[u8], off: usize) -> i16 {
    i16::from_le_bytes([bytes[off], bytes[off + 1]])
}

#[inline(always)]
fn baked_class<'a>(lytx: Lytx<'a>, idx: u16) -> ClassDef<'a> {
    if idx == LYTX_NO_INDEX {
        ClassDef::None
    } else {
        lytx.class_def_by_index(idx)
            .map_or(ClassDef::None, ClassDef::from_baked)
    }
}

#[inline(always)]
fn read_ligature_seconds(lytx: Lytx<'_>, is_subst: bool, sub_idx: u32) -> SetDigest {
    if let Some(aux) = lytx.subtable_aux(is_subst, sub_idx) {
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
    }
    SetDigest::full()
}

#[inline(always)]
fn pair_set_digest_may_have(
    lytx: Lytx<'_>,
    is_subst: bool,
    sub_idx: u32,
    index: usize,
    glyph: u32,
) -> Option<bool> {
    let aux = lytx.subtable_aux(is_subst, sub_idx)?;
    let byte_len = (aux.payload_count as usize).saturating_mul(24);
    let bytes = lytx.subtable_aux_payload(aux.payload_offset, byte_len)?;
    let off = index.checked_mul(24)?;
    let b = bytes.get(off..off + 24)?;
    let masks = [
        u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
        u64::from_le_bytes([b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]]),
        u64::from_le_bytes([b[16], b[17], b[18], b[19], b[20], b[21], b[22], b[23]]),
    ];
    Some(SetDigest::may_have_masks(masks, glyph))
}

#[inline(always)]
fn read_rule_set_digests<'a>(lytx: Lytx<'a>, is_subst: bool, sub_idx: u32) -> &'a [u8] {
    if let Some(aux) = lytx.subtable_aux(is_subst, sub_idx) {
        let byte_len = (aux.payload_count as usize).saturating_mul(8);
        if let Some(bytes) = lytx.subtable_aux_payload(aux.payload_offset, byte_len) {
            return bytes;
        }
    }
    &[]
}

#[inline(always)]
fn apply_static_value(
    ctx: &mut ApplyContext,
    format_bits: u16,
    x_pos: i16,
    y_pos: i16,
    x_adv: i16,
    y_adv: i16,
) -> Option<()> {
    let format = ValueFormat::from_bits_truncate(format_bits);
    let is_horizontal = ctx.buffer.direction.is_horizontal();
    let scale = ctx.scale;
    let pos = ctx.buffer.pos.get_mut(ctx.buffer.idx).likely()?;
    if format.contains(ValueFormat::X_PLACEMENT) && x_pos != 0 {
        pos.x_offset = pos.x_offset.saturating_add(scale.scale_x(i32::from(x_pos)));
    }
    if format.contains(ValueFormat::Y_PLACEMENT) && y_pos != 0 {
        pos.y_offset = pos.y_offset.saturating_add(scale.scale_y(i32::from(y_pos)));
    }
    if format.contains(ValueFormat::X_ADVANCE) && is_horizontal && x_adv != 0 {
        pos.x_advance = pos
            .x_advance
            .saturating_add(scale.scale_x(i32::from(x_adv)));
    }
    if format.contains(ValueFormat::Y_ADVANCE) && !is_horizontal && y_adv != 0 {
        pos.y_advance = pos
            .y_advance
            .saturating_sub(scale.scale_y(i32::from(y_adv)));
    }
    ctx.buffer.idx += 1;
    Some(())
}

/// Applies one native-LE `BakedFastSubtable` with a pre-resolved optional primary coverage.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_fast_subtable_with_cov(
    lytx: Lytx<'_>,
    list_data: FontData<'_>,
    is_subst: bool,
    sub_idx: u32,
    fast: BakedFastSubtable,
    primary_cov: Option<BakedCoverage<'_>>,
    ctx: &mut ApplyContext,
    glyph: u32,
    use_class_cache: bool,
    shared_second: Option<&mut SecondGlyph>,
) -> Option<()> {
    if fast.kind == FAST_KIND_FALLBACK {
        let sub = lytx.subtable(is_subst, sub_idx)?;
        let aux = lytx.subtable_aux(is_subst, sub_idx)?;
        return baked::apply_baked_subtable(
            lytx,
            list_data,
            is_subst,
            sub,
            aux,
            ctx,
            glyph,
            use_class_cache,
            shared_second,
        );
    }

    let index = primary_cov?.get(glyph)?;

    match fast.kind {
        FAST_KIND_SINGLE_SUBST1 => {
            let delta = fast.aux0 as i32;
            let mask = if (fast.flags & 1) != 0 {
                0xFF_FFFF
            } else {
                0xFFFF
            };
            let substitute = (glyph as i32).wrapping_add(delta) as u32 & mask;
            ctx.replace_glyph(substitute.into());
            Some(())
        }
        FAST_KIND_SINGLE_SUBST2 => {
            if index >= fast.aux1 {
                return None;
            }
            let b = lytx.fast_payload(fast.aux0.checked_add(index.checked_mul(2)?)?, 2)?;
            let substitute = u32::from(u16::from_le_bytes([b[0], b[1]]));
            ctx.replace_glyph(substitute.into());
            Some(())
        }
        FAST_KIND_MULTIPLE_SUBST1 => {
            let sub_data = list_data.split_off(fast.aux2 as usize)?;
            let start = fast.aux0 as usize;
            let end = start + fast.aux1 as usize;
            let width = if (fast.flags & 1) != 0 { 3 } else { 2 };
            gsub::MultipleSubst1::from_raw(sub_data, start..end, width).apply(ctx, index)
        }
        FAST_KIND_LIGATURE_SUBST1 => {
            let sub_data = list_data.split_off(fast.aux2 as usize)?;
            let start = fast.aux0 as usize;
            let end = start + fast.aux1 as usize;
            let width = if (fast.flags & 1) != 0 { 3 } else { 2 };
            let seconds = read_ligature_seconds(lytx, is_subst, sub_idx);
            gsub::LigatureSubst1::from_raw(sub_data, start..end, width, seconds).apply(ctx, index)
        }
        FAST_KIND_REVERSE_CHAIN_SUBST1 => {
            if ctx.nesting_level_left != MAX_NESTING_LEVEL {
                return None;
            }
            if index >= u32::from(fast.c) {
                return None;
            }
            let sb = lytx.fast_payload(fast.aux1.checked_add(index.checked_mul(2)?)?, 2)?;
            let substitute = u32::from(u16::from_le_bytes([sb[0], sb[1]]));

            let back_n = usize::from(fast.a);
            let look_n = usize::from(fast.b);
            let cov_bytes = lytx.fast_payload(fast.aux0, (back_n + look_n) * 2)?;

            let mut start_index = 0;
            let mut end_index = 0;
            if match_backtrack(
                ctx,
                0..back_n as u32,
                |info, i| {
                    let cov_idx = read_u16_le(cov_bytes, (i as usize) * 2);
                    lytx.flat_coverage(cov_idx)
                        .is_some_and(|cov| cov.covers(info.glyph_id))
                },
                &mut start_index,
            ) && match_lookahead(
                ctx,
                0..look_n as u32,
                |info, i| {
                    let cov_idx = read_u16_le(cov_bytes, (back_n + i as usize) * 2);
                    lytx.flat_coverage(cov_idx)
                        .is_some_and(|cov| cov.covers(info.glyph_id))
                },
                ctx.buffer.idx + 1,
                &mut end_index,
            ) {
                ctx.buffer
                    .unsafe_to_break_from_outbuffer(Some(start_index), Some(end_index));
                if ctx.replace_glyph_inplace(substitute.into()).is_none() {
                    ctx.buffer.index_failed();
                }
                return Some(());
            }
            ctx.buffer
                .unsafe_to_concat_from_outbuffer(Some(start_index), Some(end_index));
            None
        }
        FAST_KIND_SINGLE_POS1 => apply_static_value(
            ctx,
            fast.a,
            fast.b as i16,
            fast.c as i16,
            fast.d as i16,
            fast.aux0 as i16,
        ),
        FAST_KIND_SINGLE_POS2 => {
            if index >= fast.aux1 {
                return None;
            }
            let format = ValueFormat::from_bits_truncate(fast.a);
            let stride = usize::from(fast.b);
            let byte_stride = stride * 2;
            let rec_off = fast.aux0.checked_add(index.checked_mul(byte_stride as u32)?)?;
            let bytes = lytx.fast_payload(rec_off, byte_stride)?;
            let mut cursor = 0usize;
            let mut next_i16 = || -> i16 {
                let v = read_i16_le(bytes, cursor);
                cursor += 2;
                v
            };
            let x_pos = if format.contains(ValueFormat::X_PLACEMENT) {
                next_i16()
            } else {
                0
            };
            let y_pos = if format.contains(ValueFormat::Y_PLACEMENT) {
                next_i16()
            } else {
                0
            };
            let x_adv = if format.contains(ValueFormat::X_ADVANCE) {
                next_i16()
            } else {
                0
            };
            let y_adv = if format.contains(ValueFormat::Y_ADVANCE) {
                next_i16()
            } else {
                0
            };
            apply_static_value(ctx, fast.a, x_pos, y_pos, x_adv, y_adv)
        }
        FAST_KIND_PAIR_KERN1 => {
            if index >= fast.aux2 {
                return None;
            }
            let mut local_second = SecondGlyph::Unknown;
            let second = shared_second.unwrap_or(&mut local_second);
            let (second_index, buf_idx, second_gid) = second.get(ctx)?;
            let target_u32 = second_gid.to_u32();
            if pair_set_digest_may_have(lytx, is_subst, sub_idx, index as usize, target_u32)
                == Some(false)
            {
                ctx.buffer
                    .unsafe_to_concat(Some(ctx.buffer.idx), Some(second_index + 1));
                return None;
            }
            let idx_b = lytx.fast_payload(fast.aux0.checked_add(index.checked_mul(8)?)?, 8)?;
            let pair_start = u32::from_le_bytes([idx_b[0], idx_b[1], idx_b[2], idx_b[3]]);
            let pair_len = u16::from_le_bytes([idx_b[4], idx_b[5]]) as usize;
            if pair_len == 0 {
                ctx.buffer
                    .unsafe_to_concat(Some(ctx.buffer.idx), Some(second_index + 1));
                return None;
            }
            let Ok(target) = u16::try_from(target_u32) else {
                ctx.buffer
                    .unsafe_to_concat(Some(ctx.buffer.idx), Some(second_index + 1));
                return None;
            };
            let pairs = lytx.fast_payload(
                fast.aux1.checked_add(pair_start.checked_mul(4)?)?,
                pair_len * 4,
            )?;
            let mut lo = 0usize;
            let mut hi = pair_len;
            while lo < hi {
                let mid = lo + ((hi - lo) >> 1);
                let off = mid * 4;
                let g = read_u16_le(pairs, off);
                if g < target {
                    lo = mid + 1;
                } else if g > target {
                    hi = mid;
                } else {
                    let val = read_i16_le(pairs, off + 2);
                    return gpos::apply_kerning(ctx, second_index, buf_idx, val);
                }
            }
            ctx.buffer
                .unsafe_to_concat(Some(ctx.buffer.idx), Some(second_index + 1));
            None
        }
        FAST_KIND_PAIR_KERN2 => {
            let mut local_second = SecondGlyph::Unknown;
            let second = shared_second.unwrap_or(&mut local_second);
            let (second_index, buf_idx, second_gid) = second.get(ctx)?;
            let c1 = lytx
                .class_def_by_index(fast.a)
                .map_or(0, |cd| cd.get(glyph));
            let c2 = lytx
                .class_def_by_index(fast.b)
                .map_or(0, |cd| cd.get(second_gid.to_u32()));
            if c1 >= u32::from(fast.c) || c2 >= u32::from(fast.d) {
                ctx.buffer
                    .unsafe_to_concat(Some(ctx.buffer.idx), Some(second_index + 1));
                return None;
            }
            let mat_idx = (c1 as usize) * usize::from(fast.d) + (c2 as usize);
            let b = lytx.fast_payload(fast.aux0.checked_add((mat_idx * 2) as u32)?, 2)?;
            let val = i16::from_le_bytes([b[0], b[1]]);
            gpos::apply_kerning(ctx, second_index, buf_idx, val)
        }
        FAST_KIND_CHAIN_CONTEXT2 => {
            let sub_data = list_data.split_off(fast.aux2 as usize)?;
            let start = fast.aux0 as usize;
            let end = start + fast.aux1 as usize;
            let chained = (fast.flags & 1) != 0;
            let bb = baked_class(lytx, fast.a);
            let bi = baked_class(lytx, fast.b);
            let bl = baked_class(lytx, fast.c);
            let digests = read_rule_set_digests(lytx, is_subst, sub_idx);
            context::ChainContext2::from_raw(sub_data, start..end, chained, bb, bi, bl, digests)
                .apply(ctx, index, use_class_cache)
        }
        FAST_KIND_CHAIN_CONTEXT3 => {
            let chained = (fast.flags & 1) != 0;
            let back_n = usize::from(fast.a);
            let in_n = usize::from(fast.b);
            let look_n = usize::from(fast.c);
            let rec_n = usize::from(fast.d);
            let cov_bytes = lytx.fast_payload(fast.aux0, (back_n + in_n + look_n) * 2)?;

            let mut match_end = 0;
            let input_matches = match_input(
                ctx,
                0..in_n as u32,
                |info, i| {
                    let cov_idx = read_u16_le(cov_bytes, (back_n + i as usize) * 2);
                    lytx.flat_coverage(cov_idx)
                        .is_some_and(|cov| cov.covers(info.glyph_id))
                },
                &mut match_end,
                None,
            )?;

            let rec_start = fast.aux1 as usize;
            let rec_end = rec_start + rec_n * 4;
            let records: &[SequenceLookupRecord] = list_data.read_array(rec_start..rec_end).ok()?;

            if !chained {
                if !input_matches {
                    ctx.buffer
                        .unsafe_to_concat(Some(ctx.buffer.idx), Some(match_end));
                    return None;
                }
                ctx.buffer
                    .unsafe_to_break(Some(ctx.buffer.idx), Some(match_end));
                apply_lookup(ctx, in_n, match_end, records);
                return Some(());
            }

            let mut end_index = match_end;
            if !(input_matches
                && match_lookahead(
                    ctx,
                    0..look_n as u32,
                    |info, i| {
                        let cov_idx = read_u16_le(cov_bytes, (back_n + in_n + i as usize) * 2);
                        lytx.flat_coverage(cov_idx)
                            .is_some_and(|cov| cov.covers(info.glyph_id))
                    },
                    match_end,
                    &mut end_index,
                ))
            {
                ctx.buffer
                    .unsafe_to_concat(Some(ctx.buffer.idx), Some(end_index));
                return None;
            }
            let mut start_index = ctx.buffer.out_len;
            if !match_backtrack(
                ctx,
                0..back_n as u32,
                |info, i| {
                    let cov_idx = read_u16_le(cov_bytes, (i as usize) * 2);
                    lytx.flat_coverage(cov_idx)
                        .is_some_and(|cov| cov.covers(info.glyph_id))
                },
                &mut start_index,
            ) {
                ctx.buffer
                    .unsafe_to_concat_from_outbuffer(Some(start_index), Some(end_index));
                return None;
            }
            ctx.buffer
                .unsafe_to_break_from_outbuffer(Some(start_index), Some(end_index));
            apply_lookup(ctx, in_n, match_end, records);
            Some(())
        }
        _ => {
            let sub = lytx.subtable(is_subst, sub_idx)?;
            let aux = lytx.subtable_aux(is_subst, sub_idx)?;
            baked::apply_baked_subtable(
                lytx,
                list_data,
                is_subst,
                sub,
                aux,
                ctx,
                glyph,
                use_class_cache,
                shared_second,
            )
        }
    }
}

/// Applies a `LYTX` v3 lookup at the current buffer position with zero heap allocations.
#[inline]
pub(crate) fn apply_v3_lookup(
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
        let fast = lytx.fast_subtable(is_subst, sub_idx)?;
        let cov = if fast.primary_cov != LYTX_NO_INDEX {
            lytx.flat_coverage(fast.primary_cov)
        } else {
            None
        };
        let is_cached = use_hot_subtable_cache && baked.hot_subtable == 0;
        return apply_fast_subtable_with_cov(
            lytx, list_data, is_subst, sub_idx, fast, cov, ctx, glyph, is_cached, None,
        );
    }

    if baked.all_share_second_glyph() {
        let mut second = SecondGlyph::Unknown;
        for pos in 0..count {
            let sub_idx = baked.subtable_start + pos as u32;
            let Some(digest) = lytx.subtable_digest(is_subst, sub_idx) else {
                continue;
            };
            if !SetDigest::may_have_masks(digest, glyph) {
                continue;
            }
            let Some(fast) = lytx.fast_subtable(is_subst, sub_idx) else {
                continue;
            };
            let cov = if fast.primary_cov != LYTX_NO_INDEX {
                lytx.flat_coverage(fast.primary_cov)
            } else {
                None
            };
            if apply_fast_subtable_with_cov(
                lytx,
                list_data,
                is_subst,
                sub_idx,
                fast,
                cov,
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
        let Some(digest) = lytx.subtable_digest(is_subst, sub_idx) else {
            continue;
        };
        if !SetDigest::may_have_masks(digest, glyph) {
            continue;
        }
        let Some(fast) = lytx.fast_subtable(is_subst, sub_idx) else {
            continue;
        };
        let cov = if fast.primary_cov != LYTX_NO_INDEX {
            lytx.flat_coverage(fast.primary_cov)
        } else {
            None
        };
        let is_cached = use_hot_subtable_cache && hot == pos as i32;
        if apply_fast_subtable_with_cov(
            lytx, list_data, is_subst, sub_idx, fast, cov, ctx, glyph, is_cached, None,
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

/// Pass-hoisted native-LE subtable for `subtable_count <= 4` (zero heap, zero per-glyph
/// `subtable_aux` / `class_def_by_index` / `split_off` / `FontRead::read`).
pub(crate) enum PreparedFastSubtable<'a> {
    SingleSubst1 {
        digest: [u64; 3],
        cov: BakedCoverage<'a>,
        delta: i32,
        mask: u32,
    },
    SingleSubst2 {
        digest: [u64; 3],
        cov: BakedCoverage<'a>,
        substs: &'a [u8],
        count: u32,
    },
    MultipleSubst1 {
        digest: [u64; 3],
        cov: BakedCoverage<'a>,
        inner: gsub::MultipleSubst1<'a>,
    },
    LigatureSubst1 {
        digest: [u64; 3],
        cov: BakedCoverage<'a>,
        inner: gsub::LigatureSubst1<'a>,
    },
    SinglePos1 {
        digest: [u64; 3],
        cov: BakedCoverage<'a>,
        fmt: u16,
        x_pos: i16,
        y_pos: i16,
        x_adv: i16,
        y_adv: i16,
    },
    SinglePos2 {
        digest: [u64; 3],
        cov: BakedCoverage<'a>,
        fmt: u16,
        stride: usize,
        bytes: &'a [u8],
        count: u32,
    },
    PairKern1 {
        digest: [u64; 3],
        cov: BakedCoverage<'a>,
        digests: &'a [u8],
        index_bytes: &'a [u8],
        pairs_bytes: &'a [u8],
        pair_set_count: u32,
    },
    PairKern2 {
        digest: [u64; 3],
        cov: BakedCoverage<'a>,
        cd0: Option<read_fonts::tables::lytx::BakedClassDef<'a>>,
        cd1: Option<read_fonts::tables::lytx::BakedClassDef<'a>>,
        c1: u16,
        c2: u16,
        matrix: &'a [u8],
    },
    ChainContext2 {
        digest: [u64; 3],
        cov: BakedCoverage<'a>,
        inner: context::ChainContext2<'a>,
    },
    ChainContext3 {
        digest: [u64; 3],
        cov: BakedCoverage<'a>,
        lytx: Lytx<'a>,
        chained: bool,
        back_n: usize,
        in_n: usize,
        look_n: usize,
        cov_bytes: &'a [u8],
        records: &'a [SequenceLookupRecord],
    },
    Fallback(baked::BakedSingleSubtable<'a>),
}

impl<'a> PreparedFastSubtable<'a> {
    #[inline]
    pub(crate) fn from_index(
        lytx: Lytx<'a>,
        list_data: FontData<'a>,
        is_subst: bool,
        sub_idx: u32,
    ) -> Option<Self> {
        let fast = lytx.fast_subtable(is_subst, sub_idx)?;
        let digest = lytx.subtable_digest(is_subst, sub_idx)?;
        if fast.kind == FAST_KIND_FALLBACK {
            return baked::BakedSingleSubtable::from_index(lytx, list_data, is_subst, sub_idx)
                .map(Self::Fallback);
        }
        let cov = if fast.primary_cov != LYTX_NO_INDEX {
            lytx.flat_coverage(fast.primary_cov)?
        } else {
            return baked::BakedSingleSubtable::from_index(lytx, list_data, is_subst, sub_idx)
                .map(Self::Fallback);
        };
        match fast.kind {
            FAST_KIND_SINGLE_SUBST1 => Some(Self::SingleSubst1 {
                digest,
                cov,
                delta: fast.aux0 as i32,
                mask: if (fast.flags & 1) != 0 { 0xFF_FFFF } else { 0xFFFF },
            }),
            FAST_KIND_SINGLE_SUBST2 => {
                let substs = lytx.fast_payload(fast.aux0, (fast.aux1 as usize) * 2)?;
                Some(Self::SingleSubst2 {
                    digest,
                    cov,
                    substs,
                    count: fast.aux1,
                })
            }
            FAST_KIND_MULTIPLE_SUBST1 => {
                let sub_data = list_data.split_off(fast.aux2 as usize)?;
                let start = fast.aux0 as usize;
                let end = start + fast.aux1 as usize;
                let width = if (fast.flags & 1) != 0 { 3 } else { 2 };
                Some(Self::MultipleSubst1 {
                    digest,
                    cov,
                    inner: gsub::MultipleSubst1::from_raw(sub_data, start..end, width),
                })
            }
            FAST_KIND_LIGATURE_SUBST1 => {
                let sub_data = list_data.split_off(fast.aux2 as usize)?;
                let start = fast.aux0 as usize;
                let end = start + fast.aux1 as usize;
                let width = if (fast.flags & 1) != 0 { 3 } else { 2 };
                let seconds = read_ligature_seconds(lytx, is_subst, sub_idx);
                Some(Self::LigatureSubst1 {
                    digest,
                    cov,
                    inner: gsub::LigatureSubst1::from_raw(sub_data, start..end, width, seconds),
                })
            }
            FAST_KIND_SINGLE_POS1 => Some(Self::SinglePos1 {
                digest,
                cov,
                fmt: fast.a,
                x_pos: fast.b as i16,
                y_pos: fast.c as i16,
                x_adv: fast.d as i16,
                y_adv: fast.aux0 as i16,
            }),
            FAST_KIND_SINGLE_POS2 => {
                let stride = usize::from(fast.b);
                let byte_len = (fast.aux1 as usize).checked_mul(stride * 2)?;
                let bytes = lytx.fast_payload(fast.aux0, byte_len)?;
                Some(Self::SinglePos2 {
                    digest,
                    cov,
                    fmt: fast.a,
                    stride,
                    bytes,
                    count: fast.aux1,
                })
            }
            FAST_KIND_PAIR_KERN1 => {
                let digests = lytx
                    .subtable_aux(is_subst, sub_idx)
                    .and_then(|aux| {
                        lytx.subtable_aux_payload(
                            aux.payload_offset,
                            (aux.payload_count as usize).saturating_mul(24),
                        )
                    })
                    .unwrap_or(&[]);
                let index_bytes = lytx.fast_payload(fast.aux0, (fast.aux2 as usize) * 8)?;
                // Compute total pairs slice from last entry or use remaining payload
                let pairs_off = fast.aux1 as usize;
                let mut max_end = 0usize;
                for i in 0..(fast.aux2 as usize) {
                    let o = i * 8;
                    let s = u32::from_le_bytes([
                        index_bytes[o],
                        index_bytes[o + 1],
                        index_bytes[o + 2],
                        index_bytes[o + 3],
                    ]) as usize;
                    let l = u16::from_le_bytes([index_bytes[o + 4], index_bytes[o + 5]]) as usize;
                    max_end = max_end.max(s + l);
                }
                let pairs_bytes = lytx.fast_payload(pairs_off as u32, max_end * 4)?;
                Some(Self::PairKern1 {
                    digest,
                    cov,
                    digests,
                    index_bytes,
                    pairs_bytes,
                    pair_set_count: fast.aux2,
                })
            }
            FAST_KIND_PAIR_KERN2 => {
                let cd0 = if fast.a == LYTX_NO_INDEX {
                    None
                } else {
                    lytx.class_def_by_index(fast.a)
                };
                let cd1 = if fast.b == LYTX_NO_INDEX {
                    None
                } else {
                    lytx.class_def_by_index(fast.b)
                };
                let mat_bytes = usize::from(fast.c) * usize::from(fast.d) * 2;
                let matrix = lytx.fast_payload(fast.aux0, mat_bytes)?;
                Some(Self::PairKern2 {
                    digest,
                    cov,
                    cd0,
                    cd1,
                    c1: fast.c,
                    c2: fast.d,
                    matrix,
                })
            }
            FAST_KIND_CHAIN_CONTEXT2 => {
                let sub_data = list_data.split_off(fast.aux2 as usize)?;
                let start = fast.aux0 as usize;
                let end = start + fast.aux1 as usize;
                let chained = (fast.flags & 1) != 0;
                let bb = baked_class(lytx, fast.a);
                let bi = baked_class(lytx, fast.b);
                let bl = baked_class(lytx, fast.c);
                let digests = read_rule_set_digests(lytx, is_subst, sub_idx);
                Some(Self::ChainContext2 {
                    digest,
                    cov,
                    inner: context::ChainContext2::from_raw(
                        sub_data, start..end, chained, bb, bi, bl, digests,
                    ),
                })
            }
            FAST_KIND_CHAIN_CONTEXT3 => {
                let chained = (fast.flags & 1) != 0;
                let back_n = usize::from(fast.a);
                let in_n = usize::from(fast.b);
                let look_n = usize::from(fast.c);
                let rec_n = usize::from(fast.d);
                let cov_bytes = lytx.fast_payload(fast.aux0, (back_n + in_n + look_n) * 2)?;
                let rec_start = fast.aux1 as usize;
                let records = list_data.read_array(rec_start..rec_start + rec_n * 4).ok()?;
                Some(Self::ChainContext3 {
                    digest,
                    cov,
                    lytx,
                    chained,
                    back_n,
                    in_n,
                    look_n,
                    cov_bytes,
                    records,
                })
            }
            _ => baked::BakedSingleSubtable::from_index(lytx, list_data, is_subst, sub_idx)
                .map(Self::Fallback),
        }
    }

    #[inline(always)]
    pub(crate) fn may_have(&self, glyph: u32) -> bool {
        match self {
            Self::SingleSubst1 { digest, .. }
            | Self::SingleSubst2 { digest, .. }
            | Self::MultipleSubst1 { digest, .. }
            | Self::LigatureSubst1 { digest, .. }
            | Self::SinglePos1 { digest, .. }
            | Self::SinglePos2 { digest, .. }
            | Self::PairKern1 { digest, .. }
            | Self::PairKern2 { digest, .. }
            | Self::ChainContext2 { digest, .. }
            | Self::ChainContext3 { digest, .. } => SetDigest::may_have_masks(*digest, glyph),
            Self::Fallback(s) => s.may_have(glyph),
        }
    }

    #[inline(always)]
    pub(crate) fn apply(
        &self,
        ctx: &mut ApplyContext,
        glyph: u32,
        use_class_cache: bool,
        shared_second: Option<&mut SecondGlyph>,
    ) -> Option<()> {
        match self {
            Self::SingleSubst1 {
                cov, delta, mask, ..
            } => {
                cov.get(glyph)?;
                let substitute = (glyph as i32).wrapping_add(*delta) as u32 & *mask;
                ctx.replace_glyph(substitute.into());
                Some(())
            }
            Self::SingleSubst2 {
                cov, substs, count, ..
            } => {
                let index = cov.get(glyph)?;
                if index >= *count {
                    return None;
                }
                let off = (index as usize) * 2;
                let substitute = u32::from(read_u16_le(substs, off));
                ctx.replace_glyph(substitute.into());
                Some(())
            }
            Self::MultipleSubst1 { cov, inner, .. } => {
                let index = cov.get(glyph)?;
                inner.apply(ctx, index)
            }
            Self::LigatureSubst1 { cov, inner, .. } => {
                let index = cov.get(glyph)?;
                inner.apply(ctx, index)
            }
            Self::SinglePos1 {
                cov,
                fmt,
                x_pos,
                y_pos,
                x_adv,
                y_adv,
                ..
            } => {
                cov.get(glyph)?;
                apply_static_value(ctx, *fmt, *x_pos, *y_pos, *x_adv, *y_adv)
            }
            Self::SinglePos2 {
                cov,
                fmt,
                stride,
                bytes,
                count,
                ..
            } => {
                let index = cov.get(glyph)?;
                if index >= *count {
                    return None;
                }
                let format = ValueFormat::from_bits_truncate(*fmt);
                let mut cursor = (index as usize) * (*stride) * 2;
                let mut next_i16 = || -> i16 {
                    let v = read_i16_le(bytes, cursor);
                    cursor += 2;
                    v
                };
                let x_pos = if format.contains(ValueFormat::X_PLACEMENT) {
                    next_i16()
                } else {
                    0
                };
                let y_pos = if format.contains(ValueFormat::Y_PLACEMENT) {
                    next_i16()
                } else {
                    0
                };
                let x_adv = if format.contains(ValueFormat::X_ADVANCE) {
                    next_i16()
                } else {
                    0
                };
                let y_adv = if format.contains(ValueFormat::Y_ADVANCE) {
                    next_i16()
                } else {
                    0
                };
                apply_static_value(ctx, *fmt, x_pos, y_pos, x_adv, y_adv)
            }
            Self::PairKern1 {
                cov,
                digests,
                index_bytes,
                pairs_bytes,
                pair_set_count,
                ..
            } => {
                let index = cov.get(glyph)?;
                if index >= *pair_set_count {
                    return None;
                }
                let mut local_second = SecondGlyph::Unknown;
                let second = shared_second.unwrap_or(&mut local_second);
                let (second_index, buf_idx, second_gid) = second.get(ctx)?;
                let target_u32 = second_gid.to_u32();
                let d_off = (index as usize) * 24;
                if let Some(b) = digests.get(d_off..d_off + 24) {
                    let masks = [
                        u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
                        u64::from_le_bytes([b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]]),
                        u64::from_le_bytes([b[16], b[17], b[18], b[19], b[20], b[21], b[22], b[23]]),
                    ];
                    if !SetDigest::may_have_masks(masks, target_u32) {
                        ctx.buffer
                            .unsafe_to_concat(Some(ctx.buffer.idx), Some(second_index + 1));
                        return None;
                    }
                }
                let io = (index as usize) * 8;
                let pair_start = u32::from_le_bytes([
                    index_bytes[io],
                    index_bytes[io + 1],
                    index_bytes[io + 2],
                    index_bytes[io + 3],
                ]) as usize;
                let pair_len = u16::from_le_bytes([index_bytes[io + 4], index_bytes[io + 5]]) as usize;
                if pair_len == 0 {
                    ctx.buffer
                        .unsafe_to_concat(Some(ctx.buffer.idx), Some(second_index + 1));
                    return None;
                }
                let Ok(target) = u16::try_from(target_u32) else {
                    ctx.buffer
                        .unsafe_to_concat(Some(ctx.buffer.idx), Some(second_index + 1));
                    return None;
                };
                let pairs = &pairs_bytes[pair_start * 4..(pair_start + pair_len) * 4];
                let mut lo = 0usize;
                let mut hi = pair_len;
                while lo < hi {
                    let mid = lo + ((hi - lo) >> 1);
                    let off = mid * 4;
                    let g = read_u16_le(pairs, off);
                    if g < target {
                        lo = mid + 1;
                    } else if g > target {
                        hi = mid;
                    } else {
                        let val = read_i16_le(pairs, off + 2);
                        return gpos::apply_kerning(ctx, second_index, buf_idx, val);
                    }
                }
                ctx.buffer
                    .unsafe_to_concat(Some(ctx.buffer.idx), Some(second_index + 1));
                None
            }
            Self::PairKern2 {
                cov,
                cd0,
                cd1,
                c1,
                c2,
                matrix,
                ..
            } => {
                cov.get(glyph)?;
                let mut local_second = SecondGlyph::Unknown;
                let second = shared_second.unwrap_or(&mut local_second);
                let (second_index, buf_idx, second_gid) = second.get(ctx)?;
                let class1 = cd0.map_or(0, |cd| cd.get(glyph));
                let class2 = cd1.map_or(0, |cd| cd.get(second_gid.to_u32()));
                if class1 >= u32::from(*c1) || class2 >= u32::from(*c2) {
                    ctx.buffer
                        .unsafe_to_concat(Some(ctx.buffer.idx), Some(second_index + 1));
                    return None;
                }
                let off = ((class1 as usize) * usize::from(*c2) + (class2 as usize)) * 2;
                let val = read_i16_le(matrix, off);
                gpos::apply_kerning(ctx, second_index, buf_idx, val)
            }
            Self::ChainContext2 { cov, inner, .. } => {
                let index = cov.get(glyph)?;
                inner.apply(ctx, index, use_class_cache)
            }
            Self::ChainContext3 {
                cov,
                lytx,
                chained,
                back_n,
                in_n,
                look_n,
                cov_bytes,
                records,
                ..
            } => {
                cov.get(glyph)?;
                let mut match_end = 0;
                let input_matches = match_input(
                    ctx,
                    0..*in_n as u32,
                    |info, i| {
                        let cov_idx = read_u16_le(cov_bytes, (*back_n + i as usize) * 2);
                        lytx.flat_coverage(cov_idx)
                            .is_some_and(|c| c.covers(info.glyph_id))
                    },
                    &mut match_end,
                    None,
                )?;
                if !*chained {
                    if !input_matches {
                        ctx.buffer
                            .unsafe_to_concat(Some(ctx.buffer.idx), Some(match_end));
                        return None;
                    }
                    ctx.buffer
                        .unsafe_to_break(Some(ctx.buffer.idx), Some(match_end));
                    apply_lookup(ctx, *in_n, match_end, records);
                    return Some(());
                }
                let mut end_index = match_end;
                if !(input_matches
                    && match_lookahead(
                        ctx,
                        0..*look_n as u32,
                        |info, i| {
                            let cov_idx =
                                read_u16_le(cov_bytes, (*back_n + *in_n + i as usize) * 2);
                            lytx.flat_coverage(cov_idx)
                                .is_some_and(|c| c.covers(info.glyph_id))
                        },
                        match_end,
                        &mut end_index,
                    ))
                {
                    ctx.buffer
                        .unsafe_to_concat(Some(ctx.buffer.idx), Some(end_index));
                    return None;
                }
                let mut start_index = ctx.buffer.out_len;
                if !match_backtrack(
                    ctx,
                    0..*back_n as u32,
                    |info, i| {
                        let cov_idx = read_u16_le(cov_bytes, (i as usize) * 2);
                        lytx.flat_coverage(cov_idx)
                            .is_some_and(|c| c.covers(info.glyph_id))
                    },
                    &mut start_index,
                ) {
                    ctx.buffer
                        .unsafe_to_concat_from_outbuffer(Some(start_index), Some(end_index));
                    return None;
                }
                ctx.buffer
                    .unsafe_to_break_from_outbuffer(Some(start_index), Some(end_index));
                apply_lookup(ctx, *in_n, match_end, records);
                Some(())
            }
            Self::Fallback(s) => {
                if let Some(sec) = shared_second {
                    s.apply_sharing(ctx, sec)
                } else {
                    s.apply(ctx, use_class_cache)
                }
            }
        }
    }
}

/// Evaluates `would_apply` for a `LYTX` v3 GSUB lookup (delegates to v2 for cold path).
#[inline]
pub(crate) fn would_apply_v3(
    lytx: Lytx<'_>,
    list_data: FontData<'_>,
    baked: BakedLookup,
    ctx: &WouldApplyContext,
) -> Option<bool> {
    baked::would_apply_baked(lytx, list_data, baked, ctx)
}
