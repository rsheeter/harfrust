//! The lookups of GSUB and GPOS, parsed once and kept with the font tables.
//!
//! When a lookup is first used, each of its subtables is read into a
//! [`CachedSubtableKind`] that holds the parsed table together with
//! everything derived from it: coverage and class tables, digests and glyph
//! lookup caches. Applying a subtable is then one indirect call through
//! [`CachedSubtable`] that checks the kind it expects and runs.
//!
//! The parsed tables borrow the font data, so a lookup is kept in a
//! [`yoke::Yoke`] with a reference to the font's shared tables; see
//! [`CachedLookupRef`].

pub(crate) mod baked;
mod build;
mod context;
mod coverage;
pub(crate) mod fast_v3;
pub(crate) mod gpos;
mod gsub;

#[cfg(test)]
mod extended_tests;

use super::apply::{ApplyContext, MappingCache, WouldApplyContext};
use crate::budget::{Budget, Exhausted};
use crate::once::Once;
use crate::set_digest::SetDigest;
use crate::{GlyphInfo, LayoutAccelMode};
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::ops::Range;
pub(crate) use coverage::{ClassDef, Coverage};
use gpos::SecondGlyph;
use read_fonts::model::Tables;
use read_fonts::tables::lytx::Lytx;
use read_fonts::types::GlyphId;
use read_fonts::{FontData, FontRead};
use yoke::erased::ErasedArcCart;
use yoke::{Yoke, Yokeable};

/// Exact breakdown of retained heap memory inside `LookupCache` (GSUB + GPOS).
#[allow(missing_docs)]
#[derive(Clone, Debug, Default)]
pub struct LayoutHeapBreakdown {
    pub lookup_slots_bytes: usize,
    pub lookup_slots_allocs: usize,
    pub cached_lookup_boxes_bytes: usize,
    pub cached_lookup_boxes_allocs: usize,
    pub eager_subtable_vecs_bytes: usize,
    pub eager_subtable_vecs_allocs: usize,
    pub eager_subtable_count: usize,
    pub lazy_slot_arrays_bytes: usize,
    pub lazy_slot_arrays_allocs: usize,
    pub lazy_subtable_boxes_bytes: usize,
    pub lazy_subtable_boxes_allocs: usize,
    pub coverage_index_cache_bytes: usize,
    pub coverage_index_cache_allocs: usize,
    pub coverage_binary_cache_bytes: usize,
    pub coverage_binary_cache_allocs: usize,
    pub coverage_array_bytes: usize,
    pub coverage_array_allocs: usize,
    pub pair_set_digests_bytes: usize,
    pub pair_set_digests_allocs: usize,
    pub rule_set_digests_bytes: usize,
    pub rule_set_digests_allocs: usize,
    pub pair_pos2_caches_bytes: usize,
    pub pair_pos2_caches_allocs: usize,
    pub chain_class_caches_bytes: usize,
    pub chain_class_caches_allocs: usize,
    pub boxed_kind_pair_pos2_bytes: usize,
    pub boxed_kind_pair_pos2_allocs: usize,
    pub boxed_kind_pair_kern2_bytes: usize,
    pub boxed_kind_pair_kern2_allocs: usize,
    pub boxed_kind_mark_base_bytes: usize,
    pub boxed_kind_mark_base_allocs: usize,
    pub boxed_kind_mark_lig_bytes: usize,
    pub boxed_kind_mark_lig_allocs: usize,
    pub boxed_kind_mark_mark_bytes: usize,
    pub boxed_kind_mark_mark_allocs: usize,
    pub boxed_kind_chain_ctx2_bytes: usize,
    pub boxed_kind_chain_ctx2_allocs: usize,
    pub sizeof_cached_subtable: usize,
    pub sizeof_cached_lookup_ref: usize,
    pub sizeof_cached_subtable_ref: usize,
    pub subtable_kind_counts: [( &'static str, usize); 19],
}

impl LayoutHeapBreakdown {
    /// Total accounted heap bytes inside `LookupCache`.
    pub fn total_bytes(&self) -> usize {
        self.lookup_slots_bytes
            + self.cached_lookup_boxes_bytes
            + self.eager_subtable_vecs_bytes
            + self.lazy_slot_arrays_bytes
            + self.lazy_subtable_boxes_bytes
            + self.coverage_index_cache_bytes
            + self.coverage_binary_cache_bytes
            + self.coverage_array_bytes
            + self.pair_set_digests_bytes
            + self.rule_set_digests_bytes
            + self.pair_pos2_caches_bytes
            + self.chain_class_caches_bytes
            + self.boxed_kind_pair_pos2_bytes
            + self.boxed_kind_pair_kern2_bytes
            + self.boxed_kind_mark_base_bytes
            + self.boxed_kind_mark_lig_bytes
            + self.boxed_kind_mark_mark_bytes
            + self.boxed_kind_chain_ctx2_bytes
    }

    /// Total accounted heap allocations inside `LookupCache`.
    pub fn total_allocs(&self) -> usize {
        self.lookup_slots_allocs
            + self.cached_lookup_boxes_allocs
            + self.eager_subtable_vecs_allocs
            + self.lazy_slot_arrays_allocs
            + self.lazy_subtable_boxes_allocs
            + self.coverage_index_cache_allocs
            + self.coverage_binary_cache_allocs
            + self.coverage_array_allocs
            + self.pair_set_digests_allocs
            + self.rule_set_digests_allocs
            + self.pair_pos2_caches_allocs
            + self.chain_class_caches_allocs
            + self.boxed_kind_pair_pos2_allocs
            + self.boxed_kind_pair_kern2_allocs
            + self.boxed_kind_mark_base_allocs
            + self.boxed_kind_mark_lig_allocs
            + self.boxed_kind_mark_mark_allocs
            + self.boxed_kind_chain_ctx2_allocs
    }

    fn init_kind_names(&mut self) {
        self.sizeof_cached_subtable = size_of::<CachedSubtable<'static>>();
        self.sizeof_cached_lookup_ref = size_of::<CachedLookupRef>();
        self.sizeof_cached_subtable_ref = size_of::<CachedSubtableRef>();
        let names = [
            "SingleSubst1",
            "SingleSubst2",
            "MultipleSubst1",
            "AlternateSubst1",
            "LigatureSubst1",
            "ReverseChainSubst1",
            "SinglePos1",
            "SinglePos2",
            "PairPos1",
            "PairPos2",
            "PairKern1",
            "PairKern2",
            "CursivePos1",
            "MarkBasePos1",
            "MarkLigPos1",
            "MarkMarkPos1",
            "ChainContext1",
            "ChainContext2",
            "ChainContext3",
        ];
        for (slot, name) in self.subtable_kind_counts.iter_mut().zip(names) {
            slot.0 = name;
        }
    }

    fn add_subtable(&mut self, sub: &CachedSubtable<'_>) {
        match &sub.coverage_cache {
            Some(CoverageCache::Index(_)) => {
                self.coverage_index_cache_bytes += size_of::<MappingCache>();
                self.coverage_index_cache_allocs += 1;
            }
            Some(CoverageCache::Binary(_)) => {
                self.coverage_binary_cache_bytes += size_of::<BinaryCache>();
                self.coverage_binary_cache_allocs += 1;
            }
            None => {}
        }
        let kind_idx = match &sub.kind {
            CachedSubtableKind::SingleSubst1(_) => 0,
            CachedSubtableKind::SingleSubst2(_) => 1,
            CachedSubtableKind::MultipleSubst1(_) => 2,
            CachedSubtableKind::AlternateSubst1(_) => 3,
            CachedSubtableKind::LigatureSubst1(_) => 4,
            CachedSubtableKind::ReverseChainSubst1(t) => {
                let (b1, a1) = t.backtrack.heap_bytes();
                let (b2, a2) = t.lookahead.heap_bytes();
                self.coverage_array_bytes += b1 + b2;
                self.coverage_array_allocs += a1 + a2;
                5
            }
            CachedSubtableKind::SinglePos1(_) => 6,
            CachedSubtableKind::SinglePos2(_) => 7,
            CachedSubtableKind::PairPos1(t) => {
                let (b, a) = t.pair_set_digests.heap_bytes();
                self.pair_set_digests_bytes += b;
                self.pair_set_digests_allocs += a;
                8
            }
            CachedSubtableKind::PairPos2(t) => {
                self.boxed_kind_pair_pos2_bytes += size_of::<gpos::PairPos2<'static>>();
                self.boxed_kind_pair_pos2_allocs += 1;
                if t.caches.is_some() {
                    self.pair_pos2_caches_bytes += size_of::<gpos::PairPos2Caches>();
                    self.pair_pos2_caches_allocs += 1;
                }
                9
            }
            CachedSubtableKind::PairKern1(t) => {
                let (b, a) = t.pair_set_digests.heap_bytes();
                self.pair_set_digests_bytes += b;
                self.pair_set_digests_allocs += a;
                10
            }
            CachedSubtableKind::PairKern2(t) => {
                self.boxed_kind_pair_kern2_bytes += size_of::<gpos::PairKern2<'static>>();
                self.boxed_kind_pair_kern2_allocs += 1;
                if t.caches.is_some() {
                    self.pair_pos2_caches_bytes += size_of::<gpos::PairPos2Caches>();
                    self.pair_pos2_caches_allocs += 1;
                }
                11
            }
            CachedSubtableKind::CursivePos1(_) => 12,
            CachedSubtableKind::MarkBasePos1(_) => {
                self.boxed_kind_mark_base_bytes += size_of::<gpos::MarkBasePos1<'static>>();
                self.boxed_kind_mark_base_allocs += 1;
                13
            }
            CachedSubtableKind::MarkLigPos1(_) => {
                self.boxed_kind_mark_lig_bytes += size_of::<gpos::MarkLigPos1<'static>>();
                self.boxed_kind_mark_lig_allocs += 1;
                14
            }
            CachedSubtableKind::MarkMarkPos1(_) => {
                self.boxed_kind_mark_mark_bytes += size_of::<gpos::MarkMarkPos1<'static>>();
                self.boxed_kind_mark_mark_allocs += 1;
                15
            }
            CachedSubtableKind::ChainContext1(_) => 16,
            CachedSubtableKind::ChainContext2(t) => {
                self.boxed_kind_chain_ctx2_bytes += size_of::<context::ChainContext2<'static>>();
                self.boxed_kind_chain_ctx2_allocs += 1;
                if t.class_caches.is_some() {
                    self.chain_class_caches_bytes += size_of::<context::ChainClassCaches>();
                    self.chain_class_caches_allocs += 1;
                }
                let (b, a) = t.rule_set_digests.heap_bytes();
                self.rule_set_digests_bytes += b;
                self.rule_set_digests_allocs += a;
                17
            }
            CachedSubtableKind::ChainContext3(t) => {
                let (b1, a1) = t.inputs.heap_bytes();
                let (b2, a2) = t.backtrack.heap_bytes();
                let (b3, a3) = t.lookahead.heap_bytes();
                self.coverage_array_bytes += b1 + b2 + b3;
                self.coverage_array_allocs += a1 + a2 + a3;
                18
            }
        };
        self.subtable_kind_counts[kind_idx].1 += 1;
    }
}

impl LookupCache {
    pub(crate) fn accumulate_heap_breakdown(&self, out: &mut LayoutHeapBreakdown) {
        out.init_kind_names();
        let Some(lookups) = self.lookups.get() else {
            return;
        };
        if !lookups.is_empty() {
            out.lookup_slots_bytes +=
                lookups.len() * size_of::<Once<Option<Box<CachedLookupRef>>>>();
            out.lookup_slots_allocs += 1;
        }
        for cell in lookups.iter() {
            let Some(Some(lookup_box)) = cell.get() else {
                continue;
            };
            out.cached_lookup_boxes_bytes += size_of::<CachedLookupRef>();
            out.cached_lookup_boxes_allocs += 1;
            let lookup = Yoke::get(lookup_box);
            match &lookup.subtables {
                CachedSubtables::Eager(v) => {
                    if v.capacity() > 0 {
                        out.eager_subtable_vecs_bytes +=
                            v.capacity() * size_of::<CachedSubtable<'static>>();
                        out.eager_subtable_vecs_allocs += 1;
                    }
                    out.eager_subtable_count += v.len();
                    for sub in v {
                        out.add_subtable(sub);
                    }
                }
                CachedSubtables::Lazy(inner) => {
                    let lazy = &inner.lazy;
                    if !lazy.slots.is_empty() {
                        out.lazy_slot_arrays_bytes +=
                            lazy.slots.len() * size_of::<Once<Option<Box<CachedSubtableRef>>>>();
                        out.lazy_slot_arrays_allocs += 1;
                    }
                    for slot in &lazy.slots {
                        if let Some(Some(sub_box)) = slot.get() {
                            out.lazy_subtable_boxes_bytes += size_of::<CachedSubtableRef>();
                            out.lazy_subtable_boxes_allocs += 1;
                            out.add_subtable(Yoke::get(sub_box));
                        }
                    }
                }
            }
        }
    }
}

/// The lookups of GSUB or GPOS, each parsed on first use.
pub(crate) struct LookupCache {
    lookups: Once<Box<[Once<Option<Box<CachedLookupRef>>>]>>,
    count: u16,
    /// The font's shared tables, which lookups are cached against.
    tables: Option<Arc<Tables>>,
    is_subst: bool,
    budget: Option<Arc<Budget>>,
}

impl LookupCache {
    pub const EMPTY: Self = Self {
        lookups: Once::new(),
        count: 0,
        tables: None,
        is_subst: false,
        budget: None,
    };

    pub fn new(tables: Option<Arc<Tables>>, is_subst: bool, budget: Arc<Budget>) -> Self {
        let count = tables
            .as_deref()
            .map_or(0, |tables| build::lookup_count(tables, is_subst));
        Self {
            lookups: Once::new(),
            count,
            tables,
            is_subst,
            budget: Some(budget),
        }
    }

    fn slots(&self) -> &[Once<Option<Box<CachedLookupRef>>>] {
        self.lookups.get_or_init(|| {
            let count = usize::from(self.count);
            let Some(budget) = self.budget.as_ref() else {
                return Box::default();
            };
            if count == 0
                || budget.work(count).is_err()
                || budget
                    .alloc::<Once<Option<Box<CachedLookupRef>>>>(count)
                    .is_err()
            {
                return Box::default();
            }
            let mut lookups = Vec::with_capacity(count);
            lookups.resize_with(count, Once::new);
            lookups.into_boxed_slice()
        })
    }

    #[cfg(test)]
    pub fn get(&self, index: u16) -> Option<&CachedLookup<'_>> {
        self.get_with_mode(index, LayoutAccelMode::Auto)
    }

    #[inline(always)]
    pub fn get_if_cached(&self, index: u16) -> Option<Option<&CachedLookup<'_>>> {
        let lookups = self.lookups.get()?;
        let cell = lookups.get(usize::from(index))?;
        cell.get().map(|opt| opt.as_deref().map(Yoke::get))
    }

    pub fn get_with_mode(&self, index: u16, mode: LayoutAccelMode) -> Option<&CachedLookup<'_>> {
        let cell = self.slots().get(usize::from(index))?;
        // Checked before `get_or_init`, whose initializer would otherwise
        // weigh down the path taken every time.
        let lookup = match cell.get() {
            Some(lookup) => lookup,
            None => cell.get_or_init(|| {
                let budget = self.budget.as_ref()?;
                budget.alloc::<CachedLookupRef>(1).ok()?;
                cache_lookup(self.tables.clone()?, self.is_subst, index, mode, budget).map(Box::new)
            }),
        };
        lookup.as_deref().map(Yoke::get)
    }
}

/// A cached lookup kept with the data it borrows: the font's tables, or
/// the bytes of a lookup made up for a font that lacks one.
pub(crate) type CachedLookupRef = Yoke<CachedLookup<'static>, ErasedArcCart>;

/// A lazily materialized subtable kept with the font's shared tables.
pub(crate) type CachedSubtableRef = Yoke<CachedSubtable<'static>, ErasedArcCart>;

/// Parses lookup `index` of GSUB, or GPOS if `is_subst` is false.
pub(crate) fn cache_lookup(
    tables: Arc<Tables>,
    is_subst: bool,
    index: u16,
    mode: LayoutAccelMode,
    budget: &Arc<Budget>,
) -> Option<CachedLookupRef> {
    let tables_for_lazy = tables.clone();
    Yoke::try_attach_to_cart(tables, |tables| {
        build::build_lookup(&tables_for_lazy, tables, is_subst, index, mode, budget)
    })
    .ok()
    .map(Yoke::erase_arc_cart)
}

/// Parses a substitution lookup serialized on its own, as the Arabic
/// fallback makes them.
pub(crate) fn cache_synthesized_subst(data: Vec<u8>) -> Option<CachedLookupRef> {
    Yoke::try_attach_to_cart(Arc::new(data), |data: &Vec<u8>| {
        build::build_lookup_at(
            FontData::new(data),
            0,
            true,
            &Budget::for_table_bytes(data.len()),
        )
    })
    .ok()
    .map(Yoke::erase_arc_cart)
}

/// A lookup with its subtables parsed.
#[derive(Yokeable)]
pub struct CachedLookup<'a> {
    pub props: u32,
    pub is_subst: bool,
    pub is_reversed: bool,
    pub digest: SetDigest,
    pub digest_second: SetDigest,
    /// The subtable that uses the buffer's glyph-info cache, if any.
    hot_subtable: Option<usize>,
    /// Whether the hot subtable keeps glyph classes in the glyph-info cache.
    uses_class_cache: bool,
    /// Applies the subtables in turn, chosen for their number and kinds.
    walk: WalkFn,
    subtables: CachedSubtables<'a>,
}

#[derive(Yokeable)]
enum CachedSubtables<'a> {
    Eager(Vec<CachedSubtable<'a>>),
    Lazy(Box<LazyCachedSubtables<'a>>),
}

#[derive(Yokeable)]
struct LazyCachedSubtables<'a> {
    lytx: Lytx<'a>,
    lazy: LazySubtables,
}

impl<'a> CachedSubtables<'a> {
    #[cfg(test)]
    fn len(&self) -> usize {
        match self {
            Self::Eager(v) => v.len(),
            Self::Lazy(inner) => usize::from(inner.lazy.subtable_count),
        }
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[cfg(test)]
    fn iter(&self) -> core::slice::Iter<'_, CachedSubtable<'a>> {
        match self {
            Self::Eager(v) => v.iter(),
            Self::Lazy(_) => [].iter(),
        }
    }
}

struct LazySubtables {
    tables: Arc<Tables>,
    budget: Arc<Budget>,
    is_subst: bool,
    is_reversed: bool,
    use_class_defs: bool,
    subtable_start: u32,
    subtable_count: u16,
    slots: Box<[Once<Option<Box<CachedSubtableRef>>>]>,
}

impl LazySubtables {
    #[inline]
    fn get_or_build(&self, position: usize) -> Option<&CachedSubtable<'_>> {
        let slot = self.slots.get(position)?;
        let entry = match slot.get() {
            Some(entry) => entry,
            None => slot.get_or_init(|| {
                let yoke = Yoke::try_attach_to_cart(self.tables.clone(), |tables| {
                    build::build_single_lytx_subtable(
                        tables,
                        self.is_subst,
                        self.is_reversed,
                        self.use_class_defs,
                        self.subtable_start,
                        position,
                        &self.budget,
                    )
                })
                .ok()
                .map(Yoke::erase_arc_cart)?;
                Some(Box::new(yoke))
            }),
        };
        entry.as_deref().map(Yoke::get)
    }
}

/// Applies the subtables of a lookup until one applies.
type WalkFn = fn(&CachedLookup, &mut ApplyContext, bool) -> Option<()>;

impl CachedLookup<'_> {
    pub fn props(&self) -> u32 {
        self.props
    }

    pub fn is_reverse(&self) -> bool {
        self.is_reversed
    }

    pub fn digest(&self) -> &SetDigest {
        &self.digest
    }

    pub fn digest_second(&self) -> &SetDigest {
        &self.digest_second
    }

    #[inline]
    pub(crate) fn apply(&self, ctx: &mut ApplyContext, use_hot_subtable_cache: bool) -> Option<()> {
        (self.walk)(self, ctx, use_hot_subtable_cache)
    }

    /// Prepares the glyph-info class cache for the hot subtable, returning
    /// true if it is in use.
    pub(crate) fn cache_enter(&self, ctx: &mut ApplyContext) -> bool {
        if !self.uses_class_cache || !ctx.buffer.try_allocate_var(GlyphInfo::SYLLABLE_VAR) {
            return false;
        }
        for info in ctx.buffer.info_slice_mut() {
            info.set_syllable(255);
        }
        ctx.new_syllables = Some(255);
        true
    }

    pub(crate) fn cache_leave(&self, ctx: &mut ApplyContext) {
        if self.uses_class_cache {
            ctx.new_syllables = None;
            ctx.buffer.deallocate_var(GlyphInfo::SYLLABLE_VAR);
        }
    }

    pub fn would_apply(&self, ctx: &WouldApplyContext) -> Option<bool> {
        let glyph = ctx.glyphs[0].into();
        let len = match &self.subtables {
            CachedSubtables::Eager(v) => v.len(),
            CachedSubtables::Lazy(inner) => usize::from(inner.lazy.subtable_count),
        };
        if !self.digest.may_have(glyph) || !ctx.charge(1 + len) {
            return Some(false);
        }
        match &self.subtables {
            CachedSubtables::Eager(subtables) => {
                for subtable in subtables {
                    if subtable.digest.may_have(glyph)
                        && subtable.kind.would_apply(ctx, &subtable.coverage) == Some(true)
                    {
                        return Some(true);
                    }
                }
            }
            CachedSubtables::Lazy(inner) => {
                let lytx = inner.lytx;
                let lazy = &inner.lazy;
                for pos in 0..usize::from(lazy.subtable_count) {
                    let Some(digest) =
                        lytx.subtable_digest(lazy.is_subst, lazy.subtable_start + pos as u32)
                    else {
                        continue;
                    };
                    if !SetDigest::may_have_masks(digest, glyph) {
                        continue;
                    }
                    let Some(subtable) = lazy.get_or_build(pos) else {
                        continue;
                    };
                    if subtable.kind.would_apply(ctx, &subtable.coverage) == Some(true) {
                        return Some(true);
                    }
                }
            }
        }
        None
    }
}

/// Applies a lookup's only subtable. Its digest equals the lookup's,
/// which the caller has already tested.
fn walk_single(
    lookup: &CachedLookup,
    ctx: &mut ApplyContext,
    use_hot_subtable_cache: bool,
) -> Option<()> {
    let glyph = ctx.buffer.cur(0)?.glyph_id;
    let CachedSubtables::Eager(subtables) = &lookup.subtables else {
        return None;
    };
    let subtable = subtables.first()?;
    let index = subtable.coverage_index(glyph)?;
    let is_cached = use_hot_subtable_cache && lookup.hot_subtable == Some(0);
    subtable.fns.apply[is_cached as usize](subtable, ctx, index)
}

/// Applies subtables in turn.
fn walk_each(
    lookup: &CachedLookup,
    ctx: &mut ApplyContext,
    use_hot_subtable_cache: bool,
) -> Option<()> {
    let glyph = ctx.buffer.cur(0)?.glyph_id;
    let CachedSubtables::Eager(subtables) = &lookup.subtables else {
        return None;
    };
    for (position, subtable) in subtables.iter().enumerate() {
        if !subtable.digest.may_have(glyph) {
            continue;
        }
        let Some(index) = subtable.coverage_index(glyph) else {
            continue;
        };
        let is_cached = use_hot_subtable_cache && lookup.hot_subtable == Some(position);
        if subtable.fns.apply[is_cached as usize](subtable, ctx, index).is_some() {
            return Some(());
        }
        if !ctx.buffer.successful {
            return None;
        }
    }
    None
}

/// Applies subtables that adjust pairs, searching for the second glyph
/// of the pair at most once for all of them.
fn walk_sharing_second_glyph(lookup: &CachedLookup, ctx: &mut ApplyContext, _: bool) -> Option<()> {
    let glyph = ctx.buffer.cur(0)?.glyph_id;
    let CachedSubtables::Eager(subtables) = &lookup.subtables else {
        return None;
    };
    let mut second = SecondGlyph::Unknown;
    for subtable in subtables {
        if !subtable.digest.may_have(glyph) {
            continue;
        }
        let Some(index) = subtable.coverage_index(glyph) else {
            continue;
        };
        if (subtable.apply_sharing)(subtable, ctx, index, &mut second).is_some() {
            return Some(());
        }
    }
    None
}

/// Applies lazily materialized subtables in turn, gated by zero-copy `LYTX`
/// subtable `SetDigest`s before any subtable parsing or heap allocation.
fn walk_lazy_each(
    lookup: &CachedLookup,
    ctx: &mut ApplyContext,
    use_hot_subtable_cache: bool,
) -> Option<()> {
    let glyph = ctx.buffer.cur(0)?.glyph_id;
    let CachedSubtables::Lazy(inner) = &lookup.subtables else {
        return None;
    };
    let lytx = inner.lytx;
    let lazy = &inner.lazy;
    let count = usize::from(lazy.subtable_count);
    for position in 0..count {
        let Some(digest) =
            lytx.subtable_digest(lazy.is_subst, lazy.subtable_start + position as u32)
        else {
            continue;
        };
        if !SetDigest::may_have_masks(digest, glyph) {
            continue;
        }
        let Some(subtable) = lazy.get_or_build(position) else {
            continue;
        };
        let Some(index) = subtable.coverage_index(glyph) else {
            continue;
        };
        let is_cached = use_hot_subtable_cache && lookup.hot_subtable == Some(position);
        if subtable.fns.apply[is_cached as usize](subtable, ctx, index).is_some() {
            return Some(());
        }
        if !ctx.buffer.successful {
            return None;
        }
    }
    None
}

/// Applies lazily materialized pair-adjustment subtables, sharing the second
/// glyph lookup across subtables while gating on zero-copy `LYTX` digests.
fn walk_lazy_sharing_second_glyph(
    lookup: &CachedLookup,
    ctx: &mut ApplyContext,
    _: bool,
) -> Option<()> {
    let glyph = ctx.buffer.cur(0)?.glyph_id;
    let CachedSubtables::Lazy(inner) = &lookup.subtables else {
        return None;
    };
    let lytx = inner.lytx;
    let lazy = &inner.lazy;
    let mut second = SecondGlyph::Unknown;
    let count = usize::from(lazy.subtable_count);
    for position in 0..count {
        let Some(digest) =
            lytx.subtable_digest(lazy.is_subst, lazy.subtable_start + position as u32)
        else {
            continue;
        };
        if !SetDigest::may_have_masks(digest, glyph) {
            continue;
        }
        let Some(subtable) = lazy.get_or_build(position) else {
            continue;
        };
        let Some(index) = subtable.coverage_index(glyph) else {
            continue;
        };
        if (subtable.apply_sharing)(subtable, ctx, index, &mut second).is_some() {
            return Some(());
        }
    }
    None
}

/// First-input membership needs no coverage index.
type BinaryCache = crate::cache::Cache<14, 1, 256, 8>;

enum CoverageCache {
    Index(Box<MappingCache>),
    Binary(Box<BinaryCache>),
}

/// A parsed subtable and the functions that apply it.
#[derive(Yokeable)]
pub(crate) struct CachedSubtable<'a> {
    kind: CachedSubtableKind<'a>,
    /// The glyphs the subtable may apply to.
    digest: SetDigest,
    /// The coverage of the glyph that a match starts at.
    coverage: Coverage<'a>,
    coverage_cache: Option<CoverageCache>,
    /// How `kind` applies.
    fns: &'static KindFns,
    /// `fns.apply_sharing`, kept here for the pair walk.
    apply_sharing: ApplySharingFn,
}

impl CachedSubtable<'_> {
    /// The coverage index of the glyph a match would start at.
    #[inline(always)]
    fn coverage_index(&self, glyph: u32) -> Option<u32> {
        match &self.coverage_cache {
            None => self.coverage.get(glyph),
            Some(CoverageCache::Index(cache)) => match cache.get(glyph) {
                Some(MappingCache::MAX_VALUE) => None,
                Some(index) => Some(index),
                None => self.coverage_index_uncached(glyph, cache),
            },
            Some(CoverageCache::Binary(cache)) => match cache.get(glyph) {
                Some(0) => Some(0),
                Some(_) => None,
                None => self.coverage_membership_uncached(glyph, cache),
            },
        }
    }

    /// Looks up a glyph the cache doesn't hold, and remembers it. Kept out
    /// of line so the walks inline only the cache hit.
    #[inline(never)]
    fn coverage_index_uncached(&self, glyph: u32, cache: &MappingCache) -> Option<u32> {
        coverage_index_cached(|gid| self.coverage.get(gid), glyph.into(), cache)
    }

    #[inline(never)]
    fn coverage_membership_uncached(&self, glyph: u32, cache: &BinaryCache) -> Option<u32> {
        let covered = self.coverage.covers(glyph);
        cache.set(glyph, u32::from(!covered));
        // Only chained format 3 uses this cache; it ignores the index.
        covered.then_some(0)
    }
}

/// Applies a subtable of one kind at the given coverage index, returning
/// `None` for any other kind.
type ApplyFn = fn(&CachedSubtable, &mut ApplyContext, u32) -> Option<()>;

/// Applies a subtable of one kind, sharing the search for a pair's second
/// glyph with the other subtables of its lookup.
type ApplySharingFn = fn(&CachedSubtable, &mut ApplyContext, u32, &mut SecondGlyph) -> Option<()>;

/// How a kind of subtable applies.
struct KindFns {
    /// Applies without and with the glyph-info class cache.
    apply: [ApplyFn; 2],
    apply_sharing: ApplySharingFn,
    /// Whether the kind adjusts pairs and uses the shared second glyph.
    shares_second_glyph: bool,
}

/// The derived data of one kind of subtable.
trait IntoKind<'a>: Sized {
    const FNS: &'static KindFns;

    fn into_kind(self, budget: &Budget) -> Result<CachedSubtableKind<'a>, Exhausted>;
}

/// The functions of a kind that applies plainly, adjusts pairs, or keeps
/// classes in the glyph-info cache.
macro_rules! kind_fns {
    ($kind:ident) => {{
        const APPLY: ApplyFn = |subtable, ctx, index| match &subtable.kind {
            CachedSubtableKind::$kind(data) => data.apply(ctx, index),
            _ => None,
        };
        &KindFns {
            apply: [APPLY, APPLY],
            apply_sharing: never_shares,
            shares_second_glyph: false,
        }
    }};
    ($kind:ident adjusts_pairs) => {{
        const APPLY_SHARING: ApplySharingFn = |subtable, ctx, index, second| match &subtable.kind {
            CachedSubtableKind::$kind(data) => data.apply(ctx, index, second),
            _ => None,
        };
        const APPLY: ApplyFn =
            |subtable, ctx, index| APPLY_SHARING(subtable, ctx, index, &mut SecondGlyph::Unknown);
        &KindFns {
            apply: [APPLY, APPLY],
            apply_sharing: APPLY_SHARING,
            shares_second_glyph: true,
        }
    }};
    ($kind:ident uses_class_cache) => {
        &KindFns {
            apply: [
                |subtable, ctx, index| match &subtable.kind {
                    CachedSubtableKind::$kind(data) => data.apply(ctx, index, false),
                    _ => None,
                },
                |subtable, ctx, index| match &subtable.kind {
                    CachedSubtableKind::$kind(data) => data.apply(ctx, index, true),
                    _ => None,
                },
            ],
            apply_sharing: never_shares,
            shares_second_glyph: false,
        }
    };
}

/// The `apply_sharing` of kinds that don't adjust pairs, which no walk calls.
fn never_shares(
    _: &CachedSubtable,
    _: &mut ApplyContext,
    _: u32,
    _: &mut SecondGlyph,
) -> Option<()> {
    None
}

/// The payload of a kind, boxed if the kind is marked so.
macro_rules! kind_payload {
    ($data:ty) => { $data };
    ($data:ty, boxed) => { Box<$data> };
}

macro_rules! wrap_payload {
    ($value:expr, $budget:expr) => {{
        let _ = $budget;
        $value
    }};
    ($value:expr, $budget:expr, boxed) => {{
        $budget.alloc::<Self>(1)?;
        Box::new($value)
    }};
}

/// Declares the subtable kinds, the data each holds, and how it applies.
///
/// Kinds whose data is much larger than the rest are boxed, so that they
/// don't set the size of every subtable.
macro_rules! subtable_kinds {
    ($($kind:ident($data:ty) $($how:ident)? $(, $boxed:ident)?;)*) => {
        /// A parsed subtable with the data derived from it.
        pub(crate) enum CachedSubtableKind<'a> {
            $($kind(kind_payload!($data $(, $boxed)?)),)*
        }

        $(
            impl<'a> IntoKind<'a> for $data {
                const FNS: &'static KindFns = kind_fns!($kind $($how)?);

                fn into_kind(self, budget: &Budget) -> Result<CachedSubtableKind<'a>, Exhausted> {
                    Ok(CachedSubtableKind::$kind(wrap_payload!(self, budget $(, $boxed)?)))
                }
            }
        )*
    };
}

subtable_kinds! {
    SingleSubst1(gsub::SingleSubst1);
    SingleSubst2(gsub::SingleSubst2<'a>);
    MultipleSubst1(gsub::MultipleSubst1<'a>);
    AlternateSubst1(gsub::AlternateSubst1<'a>);
    LigatureSubst1(gsub::LigatureSubst1<'a>);
    ReverseChainSubst1(gsub::ReverseChainSubst1<'a>);
    SinglePos1(gpos::SinglePos1<'a>);
    SinglePos2(gpos::SinglePos2<'a>);
    PairPos1(gpos::PairPos1<'a>) adjusts_pairs;
    PairPos2(gpos::PairPos2<'a>) adjusts_pairs, boxed;
    PairKern1(gpos::PairKern1<'a>) adjusts_pairs;
    PairKern2(gpos::PairKern2<'a>) adjusts_pairs, boxed;
    CursivePos1(gpos::CursivePos1<'a>);
    MarkBasePos1(gpos::MarkBasePos1<'a>), boxed;
    MarkLigPos1(gpos::MarkLigPos1<'a>), boxed;
    MarkMarkPos1(gpos::MarkMarkPos1<'a>), boxed;
    ChainContext1(context::ChainContext1<'a>);
    ChainContext2(context::ChainContext2<'a>) uses_class_cache, boxed;
    ChainContext3(context::ChainContext3<'a>);
}

impl CachedSubtableKind<'_> {
    /// Returns whether a substitution subtable would apply, or `None` for a
    /// positioning subtable.
    fn would_apply(&self, ctx: &WouldApplyContext, coverage: &Coverage) -> Option<bool> {
        Some(match self {
            // These substitute a single glyph.
            Self::SingleSubst1(_)
            | Self::SingleSubst2(_)
            | Self::MultipleSubst1(_)
            | Self::AlternateSubst1(_)
            | Self::ReverseChainSubst1(_) => {
                ctx.glyphs.len() == 1 && coverage.covers(ctx.glyphs[0])
            }
            Self::LigatureSubst1(t) => t.would_apply(ctx, coverage),
            Self::ChainContext1(t) => t.would_apply(ctx, coverage),
            Self::ChainContext2(t) => t.would_apply(ctx, coverage),
            Self::ChainContext3(t) => t.would_apply(ctx, coverage),
            _ => return None,
        })
    }
}

/// What a lookup needs to know about one of its subtables.
trait SubtableDigests<'a> {
    /// Whether looking up the first glyph's coverage gains from a cache.
    const CACHES_COVERAGE: bool = false;

    fn caches_coverage_membership(&self) -> bool {
        false
    }

    /// The glyphs that may follow the first one in a match.
    fn digest_second(&self, _budget: &Budget) -> Result<SetDigest, Exhausted> {
        Ok(SetDigest::full())
    }

    /// How much the subtable gains from the glyph-info class cache.
    fn cache_cost(&self) -> u32 {
        0
    }
}

/// Big-endian unsigned integers of one width, two or three bytes, read from
/// an array in place. Glyph IDs, offsets and rule values of the original and
/// extended formats share code through it.
#[derive(Clone, Copy, Default)]
pub(crate) struct Uints<'a> {
    bytes: &'a [u8],
    len: u32,
    width: u8,
}

impl<'a> Uints<'a> {
    /// The integers of `width` bytes in `range` of `data`, or `None` if the
    /// range is out of bounds.
    pub fn new(data: FontData<'a>, range: Range<usize>, width: usize) -> Option<Self> {
        let bytes = data.as_bytes().get(range)?;
        let len = bytes.len() / width;
        Some(Self {
            bytes: &bytes[..len * width],
            len: len as u32,
            width: width as u8,
        })
    }

    /// `count` integers of `width` bytes at `start` of `data`.
    #[inline(always)]
    pub fn at(data: FontData<'a>, start: usize, count: usize, width: usize) -> Option<Self> {
        let end = start.checked_add(count.checked_mul(width)?)?;
        let bytes = data.as_bytes().get(start..end)?;
        Some(Self {
            bytes,
            len: count as u32,
            width: width as u8,
        })
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.len as usize
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline(always)]
    pub fn get(&self, index: usize) -> Option<u32> {
        // Branching between two fixed widths reads faster than reading any
        // width. Indices are at most 24 bits, so the products can't
        // overflow.
        if self.width == 3 {
            read_be::<3>(self.bytes, index * 3)
        } else {
            read_be::<2>(self.bytes, index * 2)
        }
    }

    #[inline(always)]
    pub fn first(&self) -> Option<u32> {
        self.get(0)
    }

    pub fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        (0..self.len()).filter_map(|index| self.get(index))
    }
}

/// The unsigned integer of `width` bytes at `pos`, which the caller has
/// checked is in bounds.
#[inline(always)]
pub(crate) fn read_uint(bytes: &[u8], pos: usize, width: usize) -> u32 {
    be_uint(&bytes[pos..pos + width])
}

/// The big-endian unsigned integer of `W` bytes at `pos`, or `None` if it
/// is out of bounds.
#[inline(always)]
pub(crate) fn read_be<const W: usize>(bytes: &[u8], pos: usize) -> Option<u32> {
    let b = bytes.get(pos..pos.checked_add(W)?)?;
    Some(match W {
        2 => u32::from(u16::from_be_bytes([b[0], b[1]])),
        3 => u32::from_be_bytes([0, b[0], b[1], b[2]]),
        _ => u32::from_be_bytes([b[0], b[1], b[2], b[3]]),
    })
}

/// The big-endian unsigned integer of two to four bytes.
#[inline(always)]
pub(crate) fn be_uint(bytes: &[u8]) -> u32 {
    match *bytes {
        [a, b] => u32::from(u16::from_be_bytes([a, b])),
        [a, b, c] => u32::from_be_bytes([0, a, b, c]),
        [a, b, c, d] => u32::from_be_bytes([a, b, c, d]),
        _ => 0,
    }
}

/// Unsigned integers of `W` bytes, read in place: glyph IDs, classes or
/// offsets whose width a hot path fixes at compile time.
#[derive(Clone, Copy)]
pub(crate) struct Values<'a, const W: usize> {
    values: &'a [[u8; W]],
}

impl<const W: usize> Default for Values<'_, W> {
    fn default() -> Self {
        Self { values: &[] }
    }
}

impl<'a, const W: usize> Values<'a, W> {
    #[inline(always)]
    pub fn at(data: FontData<'a>, start: usize, count: usize) -> Option<Self> {
        let bytes = data.as_bytes().get(start..start + count * W)?;
        Some(Self {
            values: bytemuck::cast_slice(bytes),
        })
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.values.len()
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    #[inline(always)]
    pub fn get(&self, index: usize) -> Option<u32> {
        self.values.get(index).map(be_value)
    }

    pub fn first(&self) -> Option<u32> {
        self.get(0)
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = u32> + '_ {
        self.values.iter().map(be_value)
    }
}

/// The big-endian value of `W` bytes, two or three.
#[inline(always)]
fn be_value<const W: usize>(value: &[u8; W]) -> u32 {
    if W == 2 {
        u32::from(u16::from_be_bytes([value[0], value[1]]))
    } else {
        u32::from_be_bytes([0, value[0], value[1], value[2]])
    }
}

/// An array of offsets to child tables, with the data they are relative to.
#[derive(Clone, Copy, Default)]
pub(crate) struct Offsets<'a> {
    data: FontData<'a>,
    offsets: Uints<'a>,
}

impl<'a> Offsets<'a> {
    /// The offsets of `width` bytes in `range` of `data`, relative to it.
    fn new(data: FontData<'a>, range: Range<usize>, width: usize) -> Self {
        Self {
            data,
            offsets: Uints::new(data, range, width).unwrap_or_default(),
        }
    }

    /// The offsets of `width` bytes in `range` of `data` after the first.
    fn after_first(data: FontData<'a>, range: Range<usize>, width: usize) -> Self {
        let start = range.start.saturating_add(width).min(range.end);
        Self::new(data, start..range.end, width)
    }

    fn is_null(&self, index: usize) -> bool {
        self.offsets.get(index) == Some(0)
    }

    fn len(&self) -> usize {
        self.offsets.len()
    }

    /// The data of the child table at `index`, or `None` if its offset is
    /// null or out of bounds.
    #[inline(always)]
    fn data(&self, index: usize) -> Option<FontData<'a>> {
        let offset = self.offsets.get(index)? as usize;
        if offset == 0 {
            return None;
        }
        self.data.split_off(offset)
    }

    /// Reads the child table at `index`, or `None` if its offset is null
    /// or it can't be read.
    fn get<T: FontRead<'a, Args = ()>>(&self, index: usize) -> Option<T> {
        T::read(self.data(index)?).ok()
    }
}

/// Returns the coverage index of `gid`, remembering it in `cache`.
#[inline(always)]
fn coverage_index_cached(
    coverage: impl Fn(GlyphId) -> Option<u32>,
    gid: GlyphId,
    cache: &MappingCache,
) -> Option<u32> {
    if let Some(index) = cache.get(gid.into()) {
        if index == MappingCache::MAX_VALUE {
            None
        } else {
            Some(index)
        }
    } else {
        let index = coverage(gid);
        if let Some(index) = index {
            if index < MappingCache::MAX_VALUE {
                cache.set(gid.into(), index);
            }
            Some(index)
        } else {
            cache.set(gid.into(), MappingCache::MAX_VALUE);
            None
        }
    }
}

/// Returns the class of `gid`, remembering it in `cache`.
#[inline(always)]
fn glyph_class_cached(class_def: &ClassDef, gid: GlyphId, cache: &MappingCache) -> u32 {
    match cache.get(gid.into()) {
        Some(class) => class,
        None => glyph_class_uncached(class_def, gid, cache),
    }
}

/// Looks up a class the cache doesn't hold, and remembers it. Kept out of
/// line so callers inline only the cache hit.
#[inline(never)]
fn glyph_class_uncached(class_def: &ClassDef, gid: GlyphId, cache: &MappingCache) -> u32 {
    let class = class_def.get(gid);
    cache.set(gid.into(), class);
    class
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::*;
    use crate::ot::OtCache;

    #[test]
    fn exhausted_lookups_are_memoized() {
        let tables = Arc::new(
            Tables::new(
                include_bytes!("../../../tests/fonts/rb_custom/PT_Sans-Caption-Web-Regular.ttf")
                    .to_vec(),
                0,
            )
            .unwrap(),
        );
        let budget = Arc::new(Budget::new(1 << 20, 1 << 20));
        let cache = LookupCache::new(Some(tables), true, budget.clone());
        assert!(!cache.slots().is_empty());
        budget.work(budget.remaining().0).unwrap();
        assert!(cache.get(0).is_none());
        assert!(matches!(cache.slots()[0].get(), Some(None)));
        let remaining = budget.remaining();
        assert!(cache.get(0).is_none());
        assert_eq!(budget.remaining(), remaining);
    }

    #[test]
    fn overlapping_pair_sets_exhaust_the_shared_budget() {
        let data = include_bytes!("../../../../fuzz/corpus/fuzz_shape/clusterfuzz-5665051575648256-overlapping-pair-sets.otf");
        let tables = Arc::new(Tables::new(data.to_vec(), 0).unwrap());
        let cache = OtCache::new(Some(tables));
        // Many lookup indices point at the same expensive lookup.
        for index in [53, 87, 118] {
            assert!(cache.gpos.get(index).is_none());
            assert!(matches!(
                cache.gpos.slots()[index as usize].get(),
                Some(None)
            ));
        }
        assert!(Arc::ptr_eq(
            cache.gsub.budget.as_ref().unwrap(),
            cache.gpos.budget.as_ref().unwrap()
        ));
    }

    #[test]
    fn would_apply_charges_aliased_rules_to_max_ops() {
        // A context lookup covering glyph 1, whose rule set lists one
        // two-glyph rule (second glyph 2) many times over.
        let rule_count: u16 = 1000;
        let mut bytes = alloc::vec![0, 5, 0, 0, 0, 1, 0, 8];
        bytes.extend_from_slice(&[0, 1, 0, 8, 0, 1, 0, 14]);
        bytes.extend_from_slice(&[0, 1, 0, 1, 0, 1]);
        bytes.extend_from_slice(&rule_count.to_be_bytes());
        for _ in 0..rule_count {
            bytes.extend_from_slice(&(2 + 2 * rule_count).to_be_bytes());
        }
        bytes.extend_from_slice(&[0, 2, 0, 0, 0, 2]);
        let lookup = build::build_lookup_at(
            FontData::new(&bytes),
            0,
            true,
            &Budget::for_table_bytes(bytes.len()),
        )
        .unwrap();
        let glyphs = [GlyphId::new(1), GlyphId::new(2)];
        let max_ops = core::cell::Cell::new(i32::MAX);
        let ctx = WouldApplyContext {
            glyphs: &glyphs,
            zero_context: true,
            max_ops: &max_ops,
        };
        assert_eq!(lookup.would_apply(&ctx), Some(true));
        assert!(max_ops.get() <= i32::MAX - i32::from(rule_count));
        // With fewer operations left than rules, the walk does not run.
        max_ops.set(i32::from(rule_count) - 1);
        assert_ne!(lookup.would_apply(&ctx), Some(true));
        assert!(max_ops.get() < 0);
    }

    /// Allows checking every lookup, including ones sample text won't select.
    #[test]
    #[ignore = "set HARFRUST_BUDGET_FONTS to font files or directories for calibration"]
    fn real_font_budget_headroom() {
        fn collect(path: &std::path::Path, files: &mut Vec<std::path::PathBuf>) {
            if path.is_dir() {
                for entry in std::fs::read_dir(path).unwrap() {
                    collect(&entry.unwrap().path(), files);
                }
            } else if path
                .extension()
                .is_some_and(|ext| ext == "ttf" || ext == "otf")
            {
                files.push(path.to_owned());
            }
        }
        let paths = std::env::var_os("HARFRUST_BUDGET_FONTS").expect("set HARFRUST_BUDGET_FONTS");
        let mut files = Vec::new();
        for path in std::env::split_paths(&paths) {
            collect(&path, &mut files);
        }
        files.sort();
        assert!(
            !files.is_empty(),
            "no font files found in HARFRUST_BUDGET_FONTS"
        );
        for path in files {
            let tables = Arc::new(Tables::new(std::fs::read(&path).unwrap(), 0).unwrap());
            let bytes = [tables.gsub_data(), tables.gpos_data(), tables.gdef_data()]
                .into_iter()
                .flatten()
                .map(<[u8]>::len)
                .sum::<usize>();
            let cache = OtCache::new(Some(tables));
            for lookups in [&cache.gsub, &cache.gpos] {
                for index in 0..usize::from(lookups.count) {
                    assert!(
                        lookups.get(index as u16).is_some(),
                        "lookup {index}: {}",
                        path.display()
                    );
                }
            }
            let budget = cache.gsub.budget.as_ref().unwrap();
            let (work, memory) = budget.remaining();
            let (work_limit, memory_limit) = Budget::for_table_bytes(bytes).remaining();
            std::println!(
                "{}: work {}/{work_limit}, bytes {}/{memory_limit}",
                path.display(),
                work_limit - work,
                memory_limit - memory
            );
        }
    }
}
