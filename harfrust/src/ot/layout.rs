//! OpenType layout.

use core::ops::{Index, IndexMut};

use super::apply::ApplyContext;
use super::buffer::*;
use super::set_digest::SetDigest;
use super::GlyphInfo;
use crate::aat::AatData;
use crate::ot::apply::check_glyph_property;
use crate::ot::lookup::CachedLookup;
use crate::ot::OtData;
use crate::plan::ShapePlan;
use crate::unicode::{space_fallback, GeneralCategory};
use crate::BufferFlags;
use crate::ShaperFont;

impl GlyphInfo {
    declare_buffer_var!(u16, 1, 0, GLYPH_PROPS_VAR, glyph_props, set_glyph_props);
    declare_buffer_var!(u8, 1, 2, LIG_PROPS_VAR, lig_props, set_lig_props);
    declare_buffer_var!(u8, 1, 3, SYLLABLE_VAR, syllable, set_syllable);
    declare_buffer_var!(
        u16,
        2,
        0,
        UNICODE_PROPS_VAR,
        unicode_props,
        set_unicode_props
    );
}

impl Buffer {
    pub(crate) fn allocate_unicode_vars(&mut self) {
        self.allocate_var(GlyphInfo::UNICODE_PROPS_VAR);
    }
    pub(crate) fn deallocate_unicode_vars(&mut self) {
        self.deallocate_var(GlyphInfo::UNICODE_PROPS_VAR);
    }
    pub(crate) fn assert_unicode_vars(&mut self) {
        self.assert_var(GlyphInfo::UNICODE_PROPS_VAR);
    }

    pub(crate) fn allocate_gsubgpos_vars(&mut self) {
        self.allocate_var(GlyphInfo::LIG_PROPS_VAR);
        self.allocate_var(GlyphInfo::GLYPH_PROPS_VAR);
    }
    pub(crate) fn deallocate_gsubgpos_vars(&mut self) {
        self.deallocate_var(GlyphInfo::LIG_PROPS_VAR);
        self.deallocate_var(GlyphInfo::GLYPH_PROPS_VAR);
    }
    pub(crate) fn assert_gsubgpos_vars(&mut self) {
        self.assert_var(GlyphInfo::LIG_PROPS_VAR);
        self.assert_var(GlyphInfo::GLYPH_PROPS_VAR);
    }
}

pub const MAX_NESTING_LEVEL: usize = 64;
pub const MAX_CONTEXT_LENGTH: usize = 64;
pub const MAX_SYLLABLE_LENGTH: usize = 64;

pub fn has_kerning(aat: &AatData) -> bool {
    aat.kern.is_some()
}

pub fn has_machine_kerning(aat: &AatData) -> bool {
    match aat.kern {
        Some(ref kern) => kern
            .subtables()
            .filter_map(Result::ok)
            .any(|s| s.is_state_machine()),
        None => false,
    }
}

pub fn has_cross_kerning(aat: &AatData) -> bool {
    match aat.kern {
        Some(ref kern) => kern
            .subtables()
            .filter_map(Result::ok)
            .any(|s| s.is_cross_stream()),
        None => false,
    }
}

// apply_kern

pub fn set_glyph_props<const SET_DIGEST: bool>(ot: &OtData, buffer: &mut Buffer) {
    buffer.assert_gsubgpos_vars();

    let len = buffer.len;
    for info in buffer.info.get_mut(..len).unwrap_or_default() {
        if SET_DIGEST {
            buffer.digest.add(info.glyph_id);
        }
        info.set_glyph_props(ot.glyph_props(info.as_glyph()));
        info.set_lig_props(0);
    }
}

pub fn has_glyph_classes(ot: &OtData) -> bool {
    ot.has_glyph_classes()
}

// get_gsubgpos_table

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayoutTableKind {
    Gsub = 0,
    Gpos = 1,
}

impl LayoutTableKind {
    pub fn iter() -> impl Iterator<Item = LayoutTableKind> {
        [Self::Gsub, Self::Gpos].iter().copied()
    }
}

impl<T> Index<LayoutTableKind> for [T] {
    type Output = T;

    fn index(&self, table_index: LayoutTableKind) -> &Self::Output {
        &self[table_index as usize]
    }
}

impl<T> IndexMut<LayoutTableKind> for [T] {
    fn index_mut(&mut self, table_index: LayoutTableKind) -> &mut Self::Output {
        &mut self[table_index as usize]
    }
}

/// A lookup-based layout table (GSUB or GPOS).
pub trait LayoutTable {
    /// The kind of layout table.
    const KIND: LayoutTableKind;

    /// Whether lookups in this table can be applied to the buffer in-place.
    const IN_PLACE: bool;

    /// Returns `Some(cached)` if lookup `index` is already initialized, or `None` if cold.
    fn get_if_cached(&self, index: u16) -> Option<Option<&CachedLookup<'_>>> {
        let _ = index;
        None
    }

    /// Get the lookup at the specified index.
    fn get_lookup(&self, index: u16) -> Option<&CachedLookup<'_>>;
}

/// Called before substitution lookups are performed, to ensure that glyph
/// class and other properties are set on the glyphs in the buffer.
pub fn substitute_start(ot: &OtData, buffer: &mut Buffer) {
    set_glyph_props::<false>(ot, buffer);
}

pub fn substitute_start_with_digest(ot: &OtData, buffer: &mut Buffer) {
    buffer.digest = SetDigest::new();
    set_glyph_props::<true>(ot, buffer);
}

/// Applies the lookups in the given GSUB or GPOS table.
pub fn apply_layout_table<T: LayoutTable>(
    plan: &ShapePlan,
    font: &ShaperFont<'_, '_>,
    buffer: &mut Buffer,
    table: Option<&T>,
) {
    let mut ctx = ApplyContext::new(
        T::KIND,
        font.layout(),
        font.scale,
        buffer,
        #[cfg(feature = "tracing")]
        font,
    );

    ctx.feature_mask_starts = plan.ot_map.feature_mask_starts;

    let is_subst = T::KIND == LayoutTableKind::Gsub;
    let krnx_flat = if !is_subst {
        ctx.layout.ot.krnx_for_flat_kern()
    } else {
        None
    };
    let use_v3_fast = ctx.layout.ot.use_lytx_v3_fast(is_subst);
    let use_v2_baked = !use_v3_fast && ctx.layout.ot.use_lytx_v2_subtables(is_subst);
    let hybrid_threshold = if !use_v3_fast && !use_v2_baked {
        ctx.layout.ot.hybrid_zero_copy_threshold(is_subst)
    } else {
        None
    };
    let lytx = ctx.layout.ot.lytx().filter(|l| {
        if is_subst {
            l.has_gsub_digests()
        } else {
            l.has_gpos_digests()
        }
    });
    let produce_unsafe_to_concat = ctx
        .buffer
        .flags
        .contains(BufferFlags::PRODUCE_UNSAFE_TO_CONCAT);

    for (stage_index, stage) in plan.ot_map.stages(T::KIND).iter().enumerate() {
        if let Some(table) = table {
            for lookup_map in plan.ot_map.stage_lookups(T::KIND, stage_index) {
                if let Some(krnx) = krnx_flat {
                    if lookup_map.index == krnx.kern_lookup_index()
                        && ctx.buffer.direction.is_horizontal()
                        && !produce_unsafe_to_concat
                        && apply_flat_kern_lookup(&mut ctx, krnx, lookup_map.mask)
                    {
                        continue;
                    }
                }
                if use_v3_fast || use_v2_baked {
                    let Some(lytx_ref) = lytx else {
                        continue;
                    };
                    let Some(d1) = lytx_ref.lookup_digest(is_subst, lookup_map.index) else {
                        continue;
                    };
                    if !SetDigest::may_intersect_masks(d1, &ctx.buffer.digest) {
                        continue;
                    }
                    let Some((lytx, list_data, baked)) =
                        ctx.layout.ot.baked_lookup(is_subst, lookup_map.index)
                    else {
                        continue;
                    };
                    if produce_unsafe_to_concat
                        || SetDigest::may_intersect_masks(baked.digest_second, &ctx.buffer.digest)
                    {
                        ctx.lookup_index = lookup_map.index;
                        ctx.set_lookup_mask(lookup_map.mask);
                        ctx.auto_zwj = lookup_map.auto_zwj;
                        ctx.auto_zwnj = lookup_map.auto_zwnj;
                        ctx.random_shift = lookup_map.random_shift;
                        ctx.per_syllable = lookup_map.per_syllable;
                        if use_v3_fast {
                            apply_string_v3::<T>(&mut ctx, lytx, list_data, is_subst, baked);
                        } else {
                            apply_string_baked::<T>(&mut ctx, lytx, list_data, is_subst, baked);
                        }
                    }
                    continue;
                }

                // Hybrid threshold mode: check LookupCache FIRST (1 pointer load for all <= threshold lookups!)
                if let Some((threshold, hybrid_v3)) = hybrid_threshold {
                    if let Some(cached) = table.get_if_cached(lookup_map.index) {
                        let Some(lookup) = cached else {
                            continue;
                        };
                        if lookup.digest().may_intersect(&ctx.buffer.digest)
                            && (produce_unsafe_to_concat
                                || lookup.digest_second().may_intersect(&ctx.buffer.digest))
                        {
                            ctx.lookup_index = lookup_map.index;
                            ctx.set_lookup_mask(lookup_map.mask);
                            ctx.auto_zwj = lookup_map.auto_zwj;
                            ctx.auto_zwnj = lookup_map.auto_zwnj;
                            ctx.random_shift = lookup_map.random_shift;
                            ctx.per_syllable = lookup_map.per_syllable;
                            apply_string::<T>(&mut ctx, lookup);
                        }
                        continue;
                    }
                    if let Some(lytx_ref) = lytx {
                        let Some(d1) = lytx_ref.lookup_digest(is_subst, lookup_map.index) else {
                            continue;
                        };
                        if !SetDigest::may_intersect_masks(d1, &ctx.buffer.digest) {
                            continue;
                        }
                    }
                    if let Some((lytx, list_data, baked)) =
                        ctx.layout.ot.baked_lookup(is_subst, lookup_map.index)
                    {
                        if !(produce_unsafe_to_concat
                            || SetDigest::may_intersect_masks(
                                baked.digest_second,
                                &ctx.buffer.digest,
                            ))
                        {
                            continue;
                        }
                        ctx.lookup_index = lookup_map.index;
                        ctx.set_lookup_mask(lookup_map.mask);
                        ctx.auto_zwj = lookup_map.auto_zwj;
                        ctx.auto_zwnj = lookup_map.auto_zwnj;
                        ctx.random_shift = lookup_map.random_shift;
                        ctx.per_syllable = lookup_map.per_syllable;
                        if baked.subtable_count > threshold {
                            if hybrid_v3 {
                                apply_string_v3::<T>(&mut ctx, lytx, list_data, is_subst, baked);
                            } else {
                                apply_string_baked::<T>(&mut ctx, lytx, list_data, is_subst, baked);
                            }
                        } else if let Some(lookup) = table.get_lookup(lookup_map.index) {
                            apply_string::<T>(&mut ctx, lookup);
                        }
                        continue;
                    }
                }

                let lookup = if let Some(cached) = table.get_if_cached(lookup_map.index) {
                    let Some(lookup) = cached else {
                        continue;
                    };
                    lookup
                } else {
                    if let Some(lytx) = lytx {
                        if let Some(baked) = lytx.lookup(is_subst, lookup_map.index) {
                            if !SetDigest::may_intersect_masks(baked.digest, &ctx.buffer.digest)
                                || (!produce_unsafe_to_concat
                                    && !SetDigest::may_intersect_masks(
                                        baked.digest_second,
                                        &ctx.buffer.digest,
                                    ))
                            {
                                continue;
                            }
                        }
                    }
                    let Some(lookup) = table.get_lookup(lookup_map.index) else {
                        continue;
                    };
                    lookup
                };

                message_continue!(
                    ctx,
                    "start lookup {} feature '{}'",
                    lookup_map.index,
                    crate::ot::map::MessageTag(Some(lookup_map.feature_tag))
                );

                if lookup.digest().may_intersect(&ctx.buffer.digest)
                    && (ctx
                        .buffer
                        .flags
                        .contains(BufferFlags::PRODUCE_UNSAFE_TO_CONCAT)
                        || lookup.digest_second().may_intersect(&ctx.buffer.digest))
                {
                    ctx.lookup_index = lookup_map.index;
                    ctx.set_lookup_mask(lookup_map.mask);
                    ctx.auto_zwj = lookup_map.auto_zwj;
                    ctx.auto_zwnj = lookup_map.auto_zwnj;

                    ctx.random_shift = lookup_map.random_shift;
                    ctx.per_syllable = lookup_map.per_syllable;

                    apply_string::<T>(&mut ctx, lookup);
                } else {
                    message!(
                        ctx,
                        "skipped lookup {} feature '{}' because no glyph matches",
                        lookup_map.index,
                        crate::ot::map::MessageTag(Some(lookup_map.feature_tag))
                    );
                }
                message!(
                    ctx,
                    "end lookup {} feature '{}'",
                    lookup_map.index,
                    crate::ot::map::MessageTag(Some(lookup_map.feature_tag))
                );
            }
        }

        if let Some(func) = stage.pause_func {
            let changed = func(plan, font, ctx.buffer);
            if changed.is_none() {
                ctx.buffer.index_failed();
            }
            // A pause that stopped early may still have changed the buffer.
            if changed.unwrap_or(true) {
                ctx.buffer.update_digest();
            }
        }
    }
}

/// Test-only access to the production per-pass entry, so budget-exhaustion
/// regression tests exercise the real `apply_forward`/`apply_backward` loops.
#[cfg(test)]
pub(crate) fn apply_string_for_test<T: LayoutTable>(
    ctx: &mut ApplyContext,
    lookup: &CachedLookup,
) -> bool {
    apply_string::<T>(ctx, lookup)
}

fn apply_string<T: LayoutTable>(ctx: &mut ApplyContext, lookup: &CachedLookup) -> bool {
    if ctx.buffer.is_empty() || ctx.lookup_mask() == 0 {
        return false;
    }

    // Lookups can share subtables, features can share lookups, and each
    // stage applies its lookups anew, so the number of passes over the
    // buffer is not bounded by the font size. Charge each pass for walking
    // the buffer, even if it ends up applying at no glyph. Skipping a glyph
    // is cheap, hence the division. Same as HarfBuzz's apply_string().
    if !ctx.buffer.charge_ops(ctx.buffer.len / 16) {
        return false;
    }

    let ret;
    ctx.lookup_props = lookup.props();
    ctx.update_matchers();

    if !lookup.is_reverse() {
        // in/out forward substitution/positioning
        if !T::IN_PLACE {
            ctx.buffer.clear_output();
        }
        ctx.buffer.idx = 0;
        ret = apply_forward(ctx, lookup);

        if !T::IN_PLACE {
            ctx.buffer.sync();
        }
    } else {
        // in-place backward substitution/positioning
        debug_assert!(!ctx.buffer.have_output);

        ctx.buffer.idx = ctx.buffer.len - 1;
        ret = apply_backward(ctx, lookup);
    }
    ret
}

fn apply_string_v3<T: LayoutTable>(
    ctx: &mut ApplyContext,
    lytx: read_fonts::tables::lytx::Lytx<'_>,
    list_data: read_fonts::FontData<'_>,
    is_subst: bool,
    baked: read_fonts::tables::lytx::BakedLookup,
) -> bool {
    if ctx.buffer.is_empty() || ctx.lookup_mask() == 0 {
        return false;
    }

    if !ctx.buffer.charge_ops(ctx.buffer.len / 16) {
        return false;
    }

    let ret;
    ctx.lookup_props = baked.props;
    ctx.update_matchers();

    if !baked.is_reversed() {
        if !T::IN_PLACE {
            ctx.buffer.clear_output();
        }
        ctx.buffer.idx = 0;
        ret = apply_forward_v3(ctx, lytx, list_data, is_subst, baked);

        if !T::IN_PLACE {
            ctx.buffer.sync();
        }
    } else {
        debug_assert!(!ctx.buffer.have_output);

        ctx.buffer.idx = ctx.buffer.len - 1;
        ret = apply_backward_v3(ctx, lytx, list_data, is_subst, baked);
    }
    ret
}

fn apply_forward_v3(
    ctx: &mut ApplyContext,
    lytx: read_fonts::tables::lytx::Lytx<'_>,
    list_data: read_fonts::FontData<'_>,
    is_subst: bool,
    baked: read_fonts::tables::lytx::BakedLookup,
) -> bool {
    let mut ret = false;
    let use_hot_subtable_cache = crate::ot::lookup::baked::baked_cache_enter(baked, ctx);

    let ot = ctx.layout.ot;
    let lookup_mask = ctx.lookup_mask();
    let lookup_props = ctx.lookup_props;
    let digest = baked.digest;

    if baked.subtable_count == 1 {
        let Some(single) = crate::ot::lookup::fast_v3::PreparedFastSubtable::from_index(
            lytx,
            list_data,
            is_subst,
            baked.subtable_start,
        ) else {
            if use_hot_subtable_cache {
                crate::ot::lookup::baked::baked_cache_leave(baked, ctx);
            }
            return false;
        };
        let is_cached = use_hot_subtable_cache && baked.hot_subtable == 0;
        while ctx.buffer.successful {
            let idx = ctx.buffer.idx;
            let infos = ctx.buffer.glyph_infos();
            let mut j = idx;
            while let Some(info) = infos.get(j) {
                if SetDigest::may_have_masks(digest, info.glyph_id)
                    && (info.mask & lookup_mask) != 0
                    && check_glyph_property(ot, info, lookup_props)
                {
                    break;
                }
                j += 1;
            }
            if j > idx {
                ctx.buffer.next_glyphs(j - idx);
            }
            if ctx.buffer.idx >= ctx.buffer.len {
                break;
            }
            let glyph = match ctx.buffer.cur(0) {
                Some(info) => info.glyph_id,
                None => break,
            };
            if single.apply(ctx, glyph, is_cached, None).is_some() {
                ret = true;
            } else {
                ctx.buffer.next_glyph();
            }
        }
    } else if baked.subtable_count <= 8 {
        const MAX_HOIST: usize = 8;
        let count = usize::from(baked.subtable_count);
        let mut stack: [Option<crate::ot::lookup::fast_v3::PreparedFastSubtable<'_>>; MAX_HOIST] =
            [const { None }; MAX_HOIST];
        for (pos, slot) in stack.iter_mut().take(count).enumerate() {
            *slot = crate::ot::lookup::fast_v3::PreparedFastSubtable::from_index(
                lytx,
                list_data,
                is_subst,
                baked.subtable_start + pos as u32,
            );
        }
        let subs = &stack[..count];
        let all_share = baked.all_share_second_glyph();
        let hot = baked.hot_subtable;
        while ctx.buffer.successful {
            let idx = ctx.buffer.idx;
            let infos = ctx.buffer.glyph_infos();
            let mut j = idx;
            while let Some(info) = infos.get(j) {
                if SetDigest::may_have_masks(digest, info.glyph_id)
                    && (info.mask & lookup_mask) != 0
                    && check_glyph_property(ot, info, lookup_props)
                {
                    break;
                }
                j += 1;
            }
            if j > idx {
                ctx.buffer.next_glyphs(j - idx);
            }
            if ctx.buffer.idx >= ctx.buffer.len {
                break;
            }
            let glyph = match ctx.buffer.cur(0) {
                Some(info) => info.glyph_id,
                None => break,
            };
            let mut applied = false;
            if all_share {
                let mut second = crate::ot::lookup::gpos::SecondGlyph::Unknown;
                for entry in subs {
                    let Some(sub) = entry else { continue };
                    if !sub.may_have(glyph) {
                        continue;
                    }
                    if sub.apply(ctx, glyph, false, Some(&mut second)).is_some() {
                        applied = true;
                        break;
                    }
                }
            } else {
                for (pos, entry) in subs.iter().enumerate() {
                    let Some(sub) = entry else { continue };
                    if !sub.may_have(glyph) {
                        continue;
                    }
                    let is_cached = use_hot_subtable_cache && hot == pos as i32;
                    if sub.apply(ctx, glyph, is_cached, None).is_some() {
                        applied = true;
                        break;
                    }
                    if !ctx.buffer.successful {
                        break;
                    }
                }
            }
            if applied {
                ret = true;
            } else {
                ctx.buffer.next_glyph();
            }
        }
    } else {
        while ctx.buffer.successful {
            let idx = ctx.buffer.idx;
            let infos = ctx.buffer.glyph_infos();
            let mut j = idx;
            while let Some(info) = infos.get(j) {
                if SetDigest::may_have_masks(digest, info.glyph_id)
                    && (info.mask & lookup_mask) != 0
                    && check_glyph_property(ot, info, lookup_props)
                {
                    break;
                }
                j += 1;
            }
            if j > idx {
                ctx.buffer.next_glyphs(j - idx);
            }
            if ctx.buffer.idx >= ctx.buffer.len {
                break;
            }
            if crate::ot::lookup::fast_v3::apply_v3_lookup(
                lytx,
                list_data,
                is_subst,
                baked,
                ctx,
                use_hot_subtable_cache,
            )
            .is_some()
            {
                ret = true;
            } else {
                ctx.buffer.next_glyph();
            }
        }
    }

    if use_hot_subtable_cache {
        crate::ot::lookup::baked::baked_cache_leave(baked, ctx);
    }

    ret
}

fn apply_backward_v3(
    ctx: &mut ApplyContext,
    lytx: read_fonts::tables::lytx::Lytx<'_>,
    list_data: read_fonts::FontData<'_>,
    is_subst: bool,
    baked: read_fonts::tables::lytx::BakedLookup,
) -> bool {
    let mut ret = false;
    let ot = ctx.layout.ot;
    let lookup_mask = ctx.lookup_mask();
    let lookup_props = ctx.lookup_props;
    let digest = baked.digest;

    loop {
        let candidate = ctx
            .buffer
            .info
            .get(..=ctx.buffer.idx)
            .unwrap_or_default()
            .iter()
            .rposition(|info| {
                SetDigest::may_have_masks(digest, info.glyph_id)
                    && (info.mask & lookup_mask) != 0
                    && check_glyph_property(ot, info, lookup_props)
            });

        let Some(idx) = candidate else {
            ctx.buffer.idx = 0;
            break;
        };

        ctx.buffer.idx = idx;
        ret |= crate::ot::lookup::fast_v3::apply_v3_lookup(
            lytx, list_data, is_subst, baked, ctx, false,
        )
        .is_some();

        if !ctx.buffer.successful {
            break;
        }
        if ctx.buffer.idx == 0 {
            break;
        }
        ctx.buffer.idx -= 1;
    }

    ret
}

fn apply_string_baked<T: LayoutTable>(
    ctx: &mut ApplyContext,
    lytx: read_fonts::tables::lytx::Lytx<'_>,
    list_data: read_fonts::FontData<'_>,
    is_subst: bool,
    baked: read_fonts::tables::lytx::BakedLookup,
) -> bool {
    if ctx.buffer.is_empty() || ctx.lookup_mask() == 0 {
        return false;
    }

    if !ctx.buffer.charge_ops(ctx.buffer.len / 16) {
        return false;
    }

    let ret;
    ctx.lookup_props = baked.props;
    ctx.update_matchers();

    if !baked.is_reversed() {
        if !T::IN_PLACE {
            ctx.buffer.clear_output();
        }
        ctx.buffer.idx = 0;
        ret = apply_forward_baked(ctx, lytx, list_data, is_subst, baked);

        if !T::IN_PLACE {
            ctx.buffer.sync();
        }
    } else {
        debug_assert!(!ctx.buffer.have_output);

        ctx.buffer.idx = ctx.buffer.len - 1;
        ret = apply_backward_baked(ctx, lytx, list_data, is_subst, baked);
    }
    ret
}

fn apply_forward_baked(
    ctx: &mut ApplyContext,
    lytx: read_fonts::tables::lytx::Lytx<'_>,
    list_data: read_fonts::FontData<'_>,
    is_subst: bool,
    baked: read_fonts::tables::lytx::BakedLookup,
) -> bool {
    let mut ret = false;
    let use_hot_subtable_cache = crate::ot::lookup::baked::baked_cache_enter(baked, ctx);

    let ot = ctx.layout.ot;
    let lookup_mask = ctx.lookup_mask();
    let lookup_props = ctx.lookup_props;
    let digest = baked.digest;

    if baked.subtable_count == 1 {
        let Some(single) =
            crate::ot::lookup::baked::BakedSingleSubtable::from_lookup(lytx, list_data, is_subst, baked)
        else {
            if use_hot_subtable_cache {
                crate::ot::lookup::baked::baked_cache_leave(baked, ctx);
            }
            return false;
        };
        let is_cached = use_hot_subtable_cache && baked.hot_subtable == 0;
        while ctx.buffer.successful {
            let idx = ctx.buffer.idx;
            let infos = ctx.buffer.glyph_infos();
            let mut j = idx;
            while let Some(info) = infos.get(j) {
                if SetDigest::may_have_masks(digest, info.glyph_id)
                    && (info.mask & lookup_mask) != 0
                    && check_glyph_property(ot, info, lookup_props)
                {
                    break;
                }
                j += 1;
            }

            if j > idx {
                ctx.buffer.next_glyphs(j - idx);
            }
            if ctx.buffer.idx >= ctx.buffer.len {
                break;
            }

            if single.apply(ctx, is_cached).is_some() {
                ret = true;
            } else {
                ctx.buffer.next_glyph();
            }
        }
    } else if baked.subtable_count <= 16 {
        const MAX_STACK_SUBS: usize = 16;
        let count = usize::from(baked.subtable_count);
        let mut stack: [Option<crate::ot::lookup::baked::BakedSingleSubtable<'_>>; MAX_STACK_SUBS] =
            [const { None }; MAX_STACK_SUBS];
        for (pos, slot) in stack.iter_mut().take(count).enumerate() {
            *slot = crate::ot::lookup::baked::BakedSingleSubtable::from_index(
                lytx,
                list_data,
                is_subst,
                baked.subtable_start + pos as u32,
            );
        }
        let subs = &stack[..count];
        let all_share = baked.all_share_second_glyph();
        let hot = baked.hot_subtable;
        while ctx.buffer.successful {
            let idx = ctx.buffer.idx;
            let infos = ctx.buffer.glyph_infos();
            let mut j = idx;
            while let Some(info) = infos.get(j) {
                if SetDigest::may_have_masks(digest, info.glyph_id)
                    && (info.mask & lookup_mask) != 0
                    && check_glyph_property(ot, info, lookup_props)
                {
                    break;
                }
                j += 1;
            }

            if j > idx {
                ctx.buffer.next_glyphs(j - idx);
            }
            if ctx.buffer.idx >= ctx.buffer.len {
                break;
            }

            if crate::ot::lookup::baked::apply_baked_stack_slice(
                subs,
                all_share,
                hot,
                ctx,
                use_hot_subtable_cache,
            )
            .is_some()
            {
                ret = true;
            } else {
                ctx.buffer.next_glyph();
            }
        }
    } else {
        while ctx.buffer.successful {
            let idx = ctx.buffer.idx;
            let infos = ctx.buffer.glyph_infos();
            let mut j = idx;
            while let Some(info) = infos.get(j) {
                if SetDigest::may_have_masks(digest, info.glyph_id)
                    && (info.mask & lookup_mask) != 0
                    && check_glyph_property(ot, info, lookup_props)
                {
                    break;
                }
                j += 1;
            }

            if j > idx {
                ctx.buffer.next_glyphs(j - idx);
            }
            if ctx.buffer.idx >= ctx.buffer.len {
                break;
            }

            if crate::ot::lookup::baked::apply_baked_lookup(
                lytx,
                list_data,
                is_subst,
                baked,
                ctx,
                use_hot_subtable_cache,
            )
            .is_some()
            {
                ret = true;
            } else {
                ctx.buffer.next_glyph();
            }
        }
    }

    if use_hot_subtable_cache {
        crate::ot::lookup::baked::baked_cache_leave(baked, ctx);
    }

    ret
}

fn apply_backward_baked(
    ctx: &mut ApplyContext,
    lytx: read_fonts::tables::lytx::Lytx<'_>,
    list_data: read_fonts::FontData<'_>,
    is_subst: bool,
    baked: read_fonts::tables::lytx::BakedLookup,
) -> bool {
    let mut ret = false;
    let ot = ctx.layout.ot;
    let lookup_mask = ctx.lookup_mask();
    let lookup_props = ctx.lookup_props;
    let digest = baked.digest;

    loop {
        let candidate = ctx
            .buffer
            .info
            .get(..=ctx.buffer.idx)
            .unwrap_or_default()
            .iter()
            .rposition(|info| {
                SetDigest::may_have_masks(digest, info.glyph_id)
                    && (info.mask & lookup_mask) != 0
                    && check_glyph_property(ot, info, lookup_props)
            });

        let Some(idx) = candidate else {
            ctx.buffer.idx = 0;
            break;
        };

        ctx.buffer.idx = idx;
        ret |= crate::ot::lookup::baked::apply_baked_lookup(
            lytx, list_data, is_subst, baked, ctx, false,
        )
        .is_some();

        if !ctx.buffer.successful {
            break;
        }
        if ctx.buffer.idx == 0 {
            break;
        }
        ctx.buffer.idx -= 1;
    }

    ret
}

fn apply_forward(ctx: &mut ApplyContext, lookup: &CachedLookup) -> bool {
    let mut ret = false;

    let use_hot_subtable_cache = lookup.cache_enter(ctx);

    // Loop-invariant: nested lookups save and restore lookup_props and the
    // lookup mask (see ApplyContext::recurse), so these can be
    // hoisted, letting the candidate scan below run over a slice without
    // per-glyph bounds checks.
    let ot = ctx.layout.ot;
    let lookup_mask = ctx.lookup_mask();
    let lookup_props = ctx.lookup_props;

    while ctx.buffer.successful {
        let idx = ctx.buffer.idx;
        let infos = ctx.buffer.glyph_infos();
        let mut j = idx;
        while let Some(info) = infos.get(j) {
            if lookup.digest.may_have(info.glyph_id)
                && (info.mask & lookup_mask) != 0
                && check_glyph_property(ot, info, lookup_props)
            {
                break;
            }
            j += 1;
        }

        if j > idx {
            ctx.buffer.next_glyphs(j - idx);
        }
        if ctx.buffer.idx >= ctx.buffer.len {
            break;
        }

        if lookup.apply(ctx, use_hot_subtable_cache).is_some() {
            ret = true;
        } else {
            ctx.buffer.next_glyph();
        }
    }

    if use_hot_subtable_cache {
        lookup.cache_leave(ctx);
    }

    ret
}

pub(crate) fn apply_synthesized_subst_lookup(ctx: &mut ApplyContext, lookup: &CachedLookup) {
    if ctx.buffer.is_empty() || ctx.lookup_mask() == 0 {
        return;
    }

    debug_assert!(lookup.is_subst);
    debug_assert!(!lookup.is_reverse());
    // Charged as in apply_string(), which HarfBuzz uses for these too.
    if !ctx.buffer.charge_ops(ctx.buffer.len / 16) {
        return;
    }
    ctx.lookup_props = lookup.props();
    ctx.update_matchers();
    ctx.buffer.clear_output();
    ctx.buffer.idx = 0;
    apply_forward(ctx, lookup);
    ctx.buffer.sync();
}

fn apply_backward(ctx: &mut ApplyContext, lookup: &CachedLookup) -> bool {
    let mut ret = false;
    // Loop-invariant hoisting as in apply_forward; reverse lookups don't
    // recurse, and in-place application cannot change the buffer length.
    let ot = ctx.layout.ot;
    let lookup_mask = ctx.lookup_mask();
    let lookup_props = ctx.lookup_props;

    loop {
        let candidate = ctx
            .buffer
            .info
            .get(..=ctx.buffer.idx)
            .unwrap_or_default()
            .iter()
            .rposition(|info| {
                lookup.digest.may_have(info.glyph_id)
                    && (info.mask & lookup_mask) != 0
                    && check_glyph_property(ot, info, lookup_props)
            });

        let Some(idx) = candidate else {
            ctx.buffer.idx = 0;
            break;
        };

        ctx.buffer.idx = idx;
        ret |= lookup.apply(ctx, false).is_some();

        if !ctx.buffer.successful {
            break;
        }

        if idx == 0 {
            break;
        }
        ctx.buffer.idx = idx - 1;
    }
    ret
}

/* unicode_props */

/* Design:
 * unicode_props() is a two-byte number.  The low byte includes:
 * - Modified General_Category: 5 bits.
 * - A bit each for:
 *   * Is it Default_Ignorable(); we have a modified Default_Ignorable().
 *   * Whether it's one of the four Mongolian Free Variation Selectors,
 *     CGJ, or other characters that are hidden but should not be ignored
 *     like most other Default_Ignorable()s do during GSUB matching.
 *   * Whether it's a grapheme continuation.
 *
 * The high-byte has different meanings, switched by the Gen-Cat:
 * - For Mn,Mc,Me: the modified Combining_Class.
 * - For Cf: whether it's ZWJ, ZWNJ, or something else.
 * - For Ws: index of which space character this is, if space fallback
 *   is needed, ie. we don't set this by default, only if asked to.
 *
 * Above I said "modified" General_Category. This is because we need to
 * remember Variation Selectors, and we don't have bits left. So we
 * change their Gen_Cat from Mn to Cf, and use a bit of the high byte to
 * remember them.
 */

//  enum hb_unicode_props_flags_t {
//     UPROPS_MASK_GEN_CAT	= 0x001Fu,
//     UPROPS_MASK_IGNORABLE	= 0x0020u,
//     UPROPS_MASK_HIDDEN	= 0x0040u, /* MONGOLIAN FREE VARIATION SELECTOR 1..4, or TAG characters */
//     UPROPS_MASK_CONTINUATION=0x0080u,

//     /* If GEN_CAT=FORMAT, top byte masks: */
//     UPROPS_MASK_Cf_ZWJ	= 0x0100u,
//     UPROPS_MASK_Cf_ZWNJ	= 0x0200u
//   };
//   HB_MARK_AS_FLAG_T (hb_unicode_props_flags_t);

//   static inline void
//   _hb_glyph_info_set_unicode_props (hb_glyph_info_t *info, Buffer *buffer)
//   {
//     space_fallback *unicode = buffer->unicode;
//     unsigned int u = info->codepoint;
//     unsigned int gen_cat = (unsigned int) unicode->general_category (u);
//     unsigned int props = gen_cat;

//     if (u >= 0x80u)
//     {
//       if (unlikely (unicode->is_default_ignorable (u)))
//       {
//         buffer->scratch_flags |= HB_BUFFER_SCRATCH_FLAG_HAS_DEFAULT_IGNORABLES;
//         props |=  UPROPS_MASK_IGNORABLE;
//         if (u == 0x200Cu) props |= UPROPS_MASK_Cf_ZWNJ;
//         else if (u == 0x200Du) props |= UPROPS_MASK_Cf_ZWJ;
//         /* Mongolian Free Variation Selectors need to be remembered
//          * because although we need to hide them like default-ignorables,
//          * they need to non-ignorable during shaping.  This is similar to
//          * what we do for joiners in Indic-like shapers, but since the
//          * FVSes are GC=Mn, we have use a separate bit to remember them.
//          * Fixes:
//          * https://github.com/harfbuzz/harfbuzz/issues/234 */
//         else if (unlikely (hb_in_ranges<hb_codepoint_t> (u, 0x180Bu, 0x180Du, 0x180Fu, 0x180Fu))) props |= UPROPS_MASK_HIDDEN;
//         /* TAG characters need similar treatment. Fixes:
//          * https://github.com/harfbuzz/harfbuzz/issues/463 */
//         else if (unlikely (hb_in_range<hb_codepoint_t> (u, 0xE0020u, 0xE007Fu))) props |= UPROPS_MASK_HIDDEN;
//         /* COMBINING GRAPHEME JOINER should not be skipped; at least some times.
//          * https://github.com/harfbuzz/harfbuzz/issues/554 */
//         else if (unlikely (u == 0x034Fu))
//         {
//       buffer->scratch_flags |= HB_BUFFER_SCRATCH_FLAG_HAS_CGJ;
//       props |= UPROPS_MASK_HIDDEN;
//         }
//       }

//       if (unlikely (HB_UNICODE_GENERAL_CATEGORY_IS_MARK (gen_cat)))
//       {
//         props |= UPROPS_MASK_CONTINUATION;
//         props |= unicode->modified_combining_class (u)<<8;
//       }
//     }

//     info->unicode_props() = props;
//   }

impl GlyphInfo {
    /// HB: _hb_glyph_info_set_general_category
    ///
    /// See <https://github.com/harfbuzz/harfbuzz/blob/368598b5bd9c37a15cb0fd5438b8e617e254609b/src/hb-ot-layout.hh#L260>
    #[doc(alias = "_hb_glyph_info_set_general_category")]
    #[inline]
    pub(crate) fn set_general_category(&mut self, gen_cat: GeneralCategory) {
        /* Clears top-byte. */
        let gen_cat = gen_cat.0 as u32;
        let n = (gen_cat as u16)
            | (self.unicode_props() & (0xFF & !UnicodeProps::GENERAL_CATEGORY.bits()));
        self.set_unicode_props(n);
    }

    /// HB: _hb_glyph_info_get_general_category
    ///
    /// See <https://github.com/harfbuzz/harfbuzz/blob/368598b5bd9c37a15cb0fd5438b8e617e254609b/src/hb-ot-layout.hh#L268>
    #[doc(alias = "_hb_glyph_info_get_general_category")]
    #[inline]
    pub(crate) fn general_category(&self) -> GeneralCategory {
        let n = self.unicode_props() & UnicodeProps::GENERAL_CATEGORY.bits();
        GeneralCategory(n as u8)
    }

    /// HB: _hb_glyph_info_is_unicode_mark
    ///
    /// See <https://github.com/harfbuzz/harfbuzz/blob/368598b5bd9c37a15cb0fd5438b8e617e254609b/src/hb-ot-layout.hh#L274>
    #[doc(alias = "_hb_glyph_info_is_unicode_mark")]
    #[inline]
    pub(crate) fn is_unicode_mark(&self) -> bool {
        self.general_category().is_mark()
    }

    /// HB: _hb_glyph_info_set_modified_combining_class
    ///
    /// See <https://github.com/harfbuzz/harfbuzz/blob/368598b5bd9c37a15cb0fd5438b8e617e254609b/src/hb-ot-layout.hh#L279>
    #[doc(alias = "_hb_glyph_info_set_modified_combining_class")]
    #[inline]
    pub(crate) fn set_modified_combining_class(&mut self, modified_class: u8) {
        if !self.is_unicode_mark() {
            return;
        }
        let n = ((modified_class as u16) << 8) | (self.unicode_props() & 0xFF);
        self.set_unicode_props(n);
    }

    /// HB: _hb_glyph_info_get_modified_combining_class
    ///
    /// See <https://github.com/harfbuzz/harfbuzz/blob/368598b5bd9c37a15cb0fd5438b8e617e254609b/src/hb-ot-layout.hh#L287>
    #[doc(alias = "_hb_glyph_info_get_modified_combining_class")]
    #[inline]
    pub(crate) fn modified_combining_class(&self) -> u8 {
        if self.is_unicode_mark() {
            (self.unicode_props() >> 8) as u8
        } else {
            0
        }
    }

    // TODO: use
    // #[inline]
    // pub fn info_cc(info: &hb_glyph_info_t) -> u8 {
    //     _hb_glyph_info_get_modified_combining_class(info)
    // }

    /// HB: _hb_glyph_info_is_unicode_space
    ///
    /// See <https://github.com/harfbuzz/harfbuzz/blob/368598b5bd9c37a15cb0fd5438b8e617e254609b/src/hb-ot-layout.hh#L294>
    #[doc(alias = "_hb_glyph_info_is_unicode_space")]
    #[inline]
    pub(crate) fn is_unicode_space(&self) -> bool {
        self.general_category() == GeneralCategory::SPACE_SEPARATOR
    }

    /// HB: _hb_glyph_info_set_unicode_space_fallback_type
    ///
    /// See <https://github.com/harfbuzz/harfbuzz/blob/368598b5bd9c37a15cb0fd5438b8e617e254609b/src/hb-ot-layout.hh#L300>
    #[doc(alias = "_hb_glyph_info_set_unicode_space_fallback_type")]
    #[inline]
    pub(crate) fn set_unicode_space_fallback_type(&mut self, s: space_fallback::SpaceCode) {
        if !self.is_unicode_space() {
            return;
        }
        let n = ((s as u16) << 8) | (self.unicode_props() & 0xFF);
        self.set_unicode_props(n);
    }

    /// HB: _hb_glyph_info_get_unicode_space_fallback_type
    ///
    /// See <https://github.com/harfbuzz/harfbuzz/blob/368598b5bd9c37a15cb0fd5438b8e617e254609b/src/hb-ot-layout.hh#L307>
    #[doc(alias = "_hb_glyph_info_get_unicode_space_fallback_type")]
    #[inline]
    pub(crate) fn unicode_space_fallback_type(&self) -> space_fallback::SpaceCode {
        if self.is_unicode_space() {
            (self.unicode_props() >> 8) as u8
        } else {
            space_fallback::NOT_SPACE
        }
    }

    /// HB: _hb_glyph_info_is_variation_selector
    ///
    /// See <https://github.com/harfbuzz/harfbuzz/blob/368598b5bd9c37a15cb0fd5438b8e617e254609b/src/hb-ot-layout.hh#L314>
    #[doc(alias = "_hb_glyph_info_is_variation_selector")]
    #[inline]
    pub(crate) fn is_variation_selector(&self) -> bool {
        let a = self.general_category() == GeneralCategory::FORMAT;
        let b = (self.unicode_props() & UnicodeProps::CF_VS.bits()) != 0;
        a && b
    }

    /// HB: _hb_glyph_info_set_variation_selector
    ///
    /// See <https://github.com/harfbuzz/harfbuzz/blob/368598b5bd9c37a15cb0fd5438b8e617e254609b/src/hb-ot-layout.hh#L321>
    #[doc(alias = "_hb_glyph_info_set_variation_selector")]
    #[inline]
    pub(crate) fn set_variation_selector(&mut self, customize: bool) {
        if customize {
            self.set_general_category(GeneralCategory::FORMAT);
            self.set_unicode_props(self.unicode_props() | UnicodeProps::CF_VS.bits());
        } else {
            // Reset to their original condition
            self.set_general_category(GeneralCategory::NON_SPACING_MARK);
        }
    }

    /// HB: _hb_glyph_info_is_default_ignorable
    ///
    /// See <https://github.com/harfbuzz/harfbuzz/blob/368598b5bd9c37a15cb0fd5438b8e617e254609b/src/hb-ot-layout.hh#L338>
    #[doc(alias = "_hb_glyph_info_is_default_ignorable")]
    #[inline]
    pub(crate) fn is_default_ignorable(&self) -> bool {
        let n = self.unicode_props() & UnicodeProps::IGNORABLE.bits();
        n != 0 && !self.substituted()
    }

    /// HB: _hb_glyph_info_set_default_ignorable
    ///
    /// See <https://github.com/harfbuzz/harfbuzz/blob/368598b5bd9c37a15cb0fd5438b8e617e254609b/src/hb-ot-layout.hh#L344>
    #[doc(alias = "_hb_glyph_info_set_default_ignorable")]
    #[inline]
    pub(crate) fn _set_default_ignorable(&mut self) {
        self.set_unicode_props(self.unicode_props() | UnicodeProps::IGNORABLE.bits());
    }

    /// HB: _hb_glyph_info_clear_default_ignorable
    ///
    /// See <https://github.com/harfbuzz/harfbuzz/blob/368598b5bd9c37a15cb0fd5438b8e617e254609b/src/hb-ot-layout.hh#L349>
    #[doc(alias = "_hb_glyph_info_clear_default_ignorable")]
    #[inline]
    pub(crate) fn clear_default_ignorable(&mut self) {
        let mut n = self.unicode_props();
        n &= !UnicodeProps::IGNORABLE.bits();
        self.set_unicode_props(n);
    }

    /// HB: _hb_glyph_info_is_hidden
    ///
    /// See <https://github.com/harfbuzz/harfbuzz/blob/368598b5bd9c37a15cb0fd5438b8e617e254609b/src/hb-ot-layout.hh#L354>
    #[doc(alias = "_hb_glyph_info_is_hidden")]
    #[inline]
    pub(crate) fn is_hidden(&self) -> bool {
        (self.unicode_props() & UnicodeProps::HIDDEN.bits()) != 0
    }

    //   static inline void
    //   _hb_glyph_info_unhide (hb_glyph_info_t *info)
    //   {
    //     info->unicode_props() &= ~ UPROPS_MASK_HIDDEN;
    //   }

    /// HB: _hb_glyph_info_set_continuation
    ///
    /// See <https://github.com/harfbuzz/harfbuzz/blob/368598b5bd9c37a15cb0fd5438b8e617e254609b/src/hb-ot-layout.hh#L365>
    #[doc(alias = "_hb_glyph_info_set_continuation")]
    #[inline]
    pub(crate) fn set_continuation(&mut self, scratch_flags: &mut ScratchFlags) {
        *scratch_flags |= HB_BUFFER_SCRATCH_FLAG_HAS_CONTINUATIONS;
        let mut n = self.unicode_props();
        n |= UnicodeProps::CONTINUATION.bits();
        self.set_unicode_props(n);
    }

    /// HB: _hb_glyph_info_clear_continuation
    ///
    /// See <https://github.com/harfbuzz/harfbuzz/blob/368598b5bd9c37a15cb0fd5438b8e617e254609b/src/hb-ot-layout.hh#L370>
    #[doc(alias = "_hb_glyph_info_clear_continuation")]
    #[inline]
    pub(crate) fn clear_continuation(&mut self) {
        let mut n = self.unicode_props();
        n &= !UnicodeProps::CONTINUATION.bits();
        self.set_unicode_props(n);
    }

    /// HB: _hb_glyph_info_is_continuation
    ///
    /// See <https://github.com/harfbuzz/harfbuzz/blob/368598b5bd9c37a15cb0fd5438b8e617e254609b/src/hb-ot-layout.hh#L375>
    #[doc(alias = "_hb_glyph_info_is_continuation")]
    #[inline]
    pub(crate) fn is_continuation(&self) -> bool {
        self.unicode_props() & UnicodeProps::CONTINUATION.bits() != 0
    }
}

pub(crate) fn grapheme_group(_: &GlyphInfo, b: &GlyphInfo) -> bool {
    b.is_continuation()
}

pub fn reverse_graphemes(buffer: &mut Buffer) {
    // MONOTONE_GRAPHEMES was already applied and is taken care of by grapheme_group.
    // So we just check for MONOTONE_CHARACTERS here.
    buffer.reverse_groups(
        grapheme_group,
        buffer.cluster_level == HB_BUFFER_CLUSTER_LEVEL_MONOTONE_CHARACTERS,
    );
}

impl GlyphInfo {
    /// HB: _hb_glyph_info_is_unicode_format
    ///
    /// See <https://github.com/harfbuzz/harfbuzz/blob/368598b5bd9c37a15cb0fd5438b8e617e254609b/src/hb-ot-layout.hh#L398>
    #[doc(alias = "_hb_glyph_info_is_unicode_format")]
    #[inline]
    pub(crate) fn is_unicode_format(&self) -> bool {
        self.general_category() == GeneralCategory::FORMAT
    }

    /// HB: _hb_glyph_info_is_zwnj
    ///
    /// See <https://github.com/harfbuzz/harfbuzz/blob/368598b5bd9c37a15cb0fd5438b8e617e254609b/src/hb-ot-layout.hh#L404>
    #[doc(alias = "_hb_glyph_info_is_zwnj")]
    #[inline]
    pub(crate) fn is_zwnj(&self) -> bool {
        self.is_unicode_format() && (self.unicode_props() & UnicodeProps::CF_ZWNJ.bits() != 0)
    }

    /// HB: _hb_glyph_info_is_zwj
    ///
    /// See <https://github.com/harfbuzz/harfbuzz/blob/368598b5bd9c37a15cb0fd5438b8e617e254609b/src/hb-ot-layout.hh#L409>
    #[doc(alias = "_hb_glyph_info_is_zwnj")]
    #[inline]
    pub(crate) fn is_zwj(&self) -> bool {
        self.is_unicode_format() && (self.unicode_props() & UnicodeProps::CF_ZWJ.bits() != 0)
    }

    /// HB: _hb_glyph_info_is_aat_deleted
    ///
    /// See <https://github.com/harfbuzz/harfbuzz/blob/368598b5bd9c37a15cb0fd5438b8e617e254609b/src/hb-ot-layout.hh#L426>
    #[doc(alias = "_hb_glyph_info_is_aat_deleted")]
    #[inline]
    pub(crate) fn is_aat_deleted(&self) -> bool {
        self.is_unicode_format()
            && (self.unicode_props() & UnicodeProps::CF_AAT_DELETED.bits() != 0)
    }

    /// HB: _hb_glyph_info_set_aat_deleted
    ///
    /// See <https://github.com/harfbuzz/harfbuzz/blob/368598b5bd9c37a15cb0fd5438b8e617e254609b/src/hb-ot-layout.hh#L431>
    #[doc(alias = "_hb_glyph_info_set_aat_deleted")]
    #[inline]
    pub(crate) fn set_aat_deleted(&mut self) {
        self.set_general_category(GeneralCategory::FORMAT);
        self.set_unicode_props(
            self.unicode_props()
                | UnicodeProps::CF_AAT_DELETED.bits()
                | UnicodeProps::HIDDEN.bits(),
        );
    }

    //   /* lig_props: aka lig_id / lig_comp
    //    *
    //    * When a ligature is formed:
    //    *
    //    *   - The ligature glyph and any marks in between all the same newly allocated
    //    *     lig_id,
    //    *   - The ligature glyph will get lig_num_comps set to the number of components
    //    *   - The marks get lig_comp > 0, reflecting which component of the ligature
    //    *     they were applied to.
    //    *   - This is used in GPOS to attach marks to the right component of a ligature
    //    *     in MarkLigPos,
    //    *   - Note that when marks are ligated together, much of the above is skipped
    //    *     and the current lig_id reused.
    //    *
    //    * When a multiple-substitution is done:
    //    *
    //    *   - All resulting glyphs will have lig_id = 0,
    //    *   - The resulting glyphs will have lig_comp = 0, 1, 2, ... respectively.
    //    *   - This is used in GPOS to attach marks to the first component of a
    //    *     multiple substitution in MarkBasePos.
    //    *
    //    * The numbers are also used in GPOS to do mark-to-mark positioning only
    //    * to marks that belong to the same component of the same ligature.
    //    */
    //   static inline void
    //   _hb_glyph_info_clear_lig_props (hb_glyph_info_t *info)
    //   {
    //     info->lig_props() = 0;
    //   }

    const IS_LIG_BASE: u8 = 0x10;

    /// HB: _hb_glyph_info_set_lig_props_for_ligature
    ///
    /// See <https://github.com/harfbuzz/harfbuzz/blob/368598b5bd9c37a15cb0fd5438b8e617e254609b/src/hb-ot-layout.hh#L472>
    #[doc(alias = "_hb_glyph_info_set_lig_props_for_ligature")]
    #[inline]
    pub(crate) fn set_lig_props_for_ligature(&mut self, lig_id: u8, lig_num_comps: u8) {
        self.set_lig_props((lig_id << 5) | Self::IS_LIG_BASE | (lig_num_comps & 0x0F));
    }

    /// HB: _hb_glyph_info_set_lig_props_for_mark
    ///
    /// See <https://github.com/harfbuzz/harfbuzz/blob/368598b5bd9c37a15cb0fd5438b8e617e254609b/src/hb-ot-layout.hh#L480>
    #[doc(alias = "_hb_glyph_info_set_lig_props_for_mark")]
    #[inline]
    pub(crate) fn set_lig_props_for_mark(&mut self, lig_id: u8, lig_comp: u8) {
        self.set_lig_props((lig_id << 5) | (lig_comp & 0x0F));
    }

    /// HB: _hb_glyph_info_set_lig_props_for_component
    ///
    /// See <https://github.com/harfbuzz/harfbuzz/blob/368598b5bd9c37a15cb0fd5438b8e617e254609b/src/hb-ot-layout.hh#L488>
    #[doc(alias = "_hb_glyph_info_set_lig_props_for_component")]
    #[inline]
    pub(crate) fn set_lig_props_for_component(&mut self, comp: u8) {
        self.set_lig_props_for_mark(0, comp);
    }

    /// HB: _hb_glyph_info_get_lig_id
    ///
    /// See <https://github.com/harfbuzz/harfbuzz/blob/368598b5bd9c37a15cb0fd5438b8e617e254609b/src/hb-ot-layout.hh#L494>
    #[doc(alias = "_hb_glyph_info_get_lig_id")]
    #[inline]
    pub(crate) fn lig_id(&self) -> u8 {
        self.lig_props() >> 5
    }

    /// HB: _hb_glyph_info_ligated_internal
    ///
    /// See <https://github.com/harfbuzz/harfbuzz/blob/368598b5bd9c37a15cb0fd5438b8e617e254609b/src/hb-ot-layout.hh#L500>
    #[doc(alias = "_hb_glyph_info_ligated_internal")]
    #[inline]
    pub(crate) fn ligated_internal(&self) -> bool {
        self.lig_props() & Self::IS_LIG_BASE != 0
    }

    /// HB: _hb_glyph_info_get_lig_comp
    ///
    /// See <https://github.com/harfbuzz/harfbuzz/blob/368598b5bd9c37a15cb0fd5438b8e617e254609b/src/hb-ot-layout.hh#L506>
    #[doc(alias = "_hb_glyph_info_get_lig_comp")]
    #[inline]
    pub(crate) fn lig_comp(&self) -> u8 {
        if self.ligated_internal() {
            0
        } else {
            self.lig_props() & 0x0F
        }
    }

    /// HB: _hb_glyph_info_get_lig_num_comps
    ///
    /// See <https://github.com/harfbuzz/harfbuzz/blob/368598b5bd9c37a15cb0fd5438b8e617e254609b/src/hb-ot-layout.hh#L515>
    #[doc(alias = "_hb_glyph_info_get_lig_num_comps")]
    #[inline]
    pub(crate) fn lig_num_comps(&self) -> u8 {
        if self.glyph_props() & GlyphPropsFlags::LIGATURE.bits() != 0 && self.ligated_internal() {
            self.lig_props() & 0x0F
        } else {
            1
        }
    }

    //   /* glyph_props: */
    //   static inline void
    //   _hb_glyph_info_set_glyph_props (hb_glyph_info_t *info, unsigned int props)
    //   {
    //     info->glyph_props() = props;
    //   }

    //   static inline unsigned int
    //   _hb_glyph_info_get_glyph_props (const hb_glyph_info_t *info)
    //   {
    //     return info->glyph_props();
    //   }

    /// HB: _hb_glyph_info_is_base_glyph
    ///
    /// See <https://github.com/harfbuzz/harfbuzz/blob/368598b5bd9c37a15cb0fd5438b8e617e254609b/src/hb-ot-layout.hh#L548>
    #[doc(alias = "_hb_glyph_info_is_base_glyph")]
    #[inline]
    pub(crate) fn is_base_glyph(&self) -> bool {
        self.glyph_props() & GlyphPropsFlags::BASE_GLYPH.bits() != 0
    }

    /// HB: _hb_glyph_info_is_ligature
    ///
    /// See <https://github.com/harfbuzz/harfbuzz/blob/368598b5bd9c37a15cb0fd5438b8e617e254609b/src/hb-ot-layout.hh#L554>
    #[doc(alias = "_hb_glyph_info_is_ligature")]
    #[inline]
    pub(crate) fn is_ligature(&self) -> bool {
        self.glyph_props() & GlyphPropsFlags::LIGATURE.bits() != 0
    }

    /// HB: _hb_glyph_info_is_mark
    ///
    /// See <https://github.com/harfbuzz/harfbuzz/blob/368598b5bd9c37a15cb0fd5438b8e617e254609b/src/hb-ot-layout.hh#L560>
    #[doc(alias = "_hb_glyph_info_is_mark")]
    #[inline]
    pub(crate) fn is_mark(&self) -> bool {
        self.glyph_props() & GlyphPropsFlags::MARK.bits() != 0
    }

    /// HB: _hb_glyph_info_substituted
    ///
    /// See <https://github.com/harfbuzz/harfbuzz/blob/368598b5bd9c37a15cb0fd5438b8e617e254609b/src/hb-ot-layout.hh#L566>
    #[doc(alias = "_hb_glyph_info_substituted")]
    #[inline]
    pub(crate) fn substituted(&self) -> bool {
        self.glyph_props() & GlyphPropsFlags::SUBSTITUTED.bits() != 0
    }

    /// HB: _hb_glyph_info_ligated
    ///
    /// See <https://github.com/harfbuzz/harfbuzz/blob/368598b5bd9c37a15cb0fd5438b8e617e254609b/src/hb-ot-layout.hh#L572>
    #[doc(alias = "_hb_glyph_info_ligated")]
    #[inline]
    pub(crate) fn ligated(&self) -> bool {
        self.glyph_props() & GlyphPropsFlags::LIGATED.bits() != 0
    }

    /// HB: _hb_glyph_info_multiplied
    ///
    /// See <https://github.com/harfbuzz/harfbuzz/blob/368598b5bd9c37a15cb0fd5438b8e617e254609b/src/hb-ot-layout.hh#L578>
    #[doc(alias = "_hb_glyph_info_multiplied")]
    #[inline]
    pub(crate) fn multiplied(&self) -> bool {
        self.glyph_props() & GlyphPropsFlags::MULTIPLIED.bits() != 0
    }

    /// Returns the number of components this glyph contributes when forming a ligature.
    #[inline]
    pub(crate) fn lig_num_comps_in_ligation(&self) -> u8 {
        // When a glyph is decomposed by a MultipleSubst and its pieces later become
        // components of a ligature, the pieces belong to the same ligature component
        // as the first piece, matching how MarkBasePos attaches marks only to the
        // first piece. So the non-first pieces contribute no extra component.
        // https://github.com/harfbuzz/harfbuzz/issues/4969
        if self.multiplied() && self.lig_comp() != 0 {
            0
        } else {
            self.lig_num_comps()
        }
    }

    /// HB: _hb_glyph_info_ligated_and_didnt_multiply
    ///
    /// See <https://github.com/harfbuzz/harfbuzz/blob/368598b5bd9c37a15cb0fd5438b8e617e254609b/src/hb-ot-layout.hh#L584>
    #[doc(alias = "_hb_glyph_info_ligated_and_didnt_multiply")]
    #[inline]
    pub(crate) fn ligated_and_didnt_multiply(&self) -> bool {
        self.ligated() && !self.multiplied()
    }

    /// HB: _hb_glyph_info_clear_ligated_and_multiplied
    ///
    /// See <https://github.com/harfbuzz/harfbuzz/blob/368598b5bd9c37a15cb0fd5438b8e617e254609b/src/hb-ot-layout.hh#L590>
    #[doc(alias = "_hb_glyph_info_clear_ligated_and_multiplied")]
    #[inline]
    pub(crate) fn clear_ligated_and_multiplied(&mut self) {
        let mut n = self.glyph_props();
        n &= !(GlyphPropsFlags::LIGATED | GlyphPropsFlags::MULTIPLIED).bits();
        self.set_glyph_props(n);
    }

    /// HB: _hb_glyph_info_clear_substituted
    ///
    /// See <https://github.com/harfbuzz/harfbuzz/blob/368598b5bd9c37a15cb0fd5438b8e617e254609b/src/hb-ot-layout.hh#L597>
    #[doc(alias = "_hb_glyph_info_clear_substituted")]
    #[inline]
    pub(crate) fn clear_substituted(&mut self) {
        let mut n = self.glyph_props();
        n &= !GlyphPropsFlags::SUBSTITUTED.bits();
        self.set_glyph_props(n);
    }
}

pub fn clear_substitution_flags(
    _: &ShapePlan,
    _: &ShaperFont<'_, '_>,
    buffer: &mut Buffer,
) -> Option<bool> {
    for info in buffer.info_slice_mut() {
        info.clear_substituted();
    }

    Some(false)
}

/// Applies a zero-copy `KRNX` flat kerning lookup directly to `ctx.buffer` without
/// allocating `PairPos2Caches`, `MappingCache`, or `LookupCache` entries.
/// Returns `true` if handled, or `false` to fall back to standard HarfRust `GPOS`.
#[inline]
fn apply_flat_kern_lookup(
    ctx: &mut ApplyContext,
    krnx: read_fonts::tables::krnx::Krnx<'_>,
    mask: crate::Mask,
) -> bool {
    let flags = krnx.kern_lookup_flags();
    let ignore_marks = if flags == 0 {
        false
    } else if flags == crate::ot::lookup_flags::IGNORE_MARKS {
        true
    } else {
        return false;
    };

    let len = ctx.buffer.len;
    if len < 2 {
        return true;
    }
    let scale = ctx.scale;
    let infos = &ctx.buffer.info[..len];
    let positions = &mut ctx.buffer.pos[..len];

    if !ignore_marks {
        for i in 0..len - 1 {
            if (infos[i].mask & mask) == 0 || (infos[i + 1].mask & mask) == 0 {
                continue;
            }
            let k = krnx.kern_pair(infos[i].glyph_id, infos[i + 1].glyph_id);
            if k != 0 {
                positions[i].x_advance = positions[i]
                    .x_advance
                    .saturating_add(scale.scale_x(i32::from(k)));
            }
        }
    } else {
        for i in 0..len - 1 {
            if (infos[i].mask & mask) == 0 || infos[i].is_mark() {
                continue;
            }
            let mut j = i + 1;
            while j < len && infos[j].is_mark() {
                j += 1;
            }
            if j >= len {
                break;
            }
            if (infos[j].mask & mask) == 0 {
                continue;
            }
            let k = krnx.kern_pair(infos[i].glyph_id, infos[j].glyph_id);
            if k != 0 {
                positions[i].x_advance = positions[i]
                    .x_advance
                    .saturating_add(scale.scale_x(i32::from(k)));
            }
        }
    }
    true
}
