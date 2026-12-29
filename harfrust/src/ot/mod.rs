use self::apply::MappingCache;
use self::layout::LayoutTableKind;
use super::buffer::GlyphPropsFlags;
use super::{set_digest::SetDigest, tag::TagExt};
use crate::budget::{Budget, Exhausted};
use crate::once::Once;
use crate::{LayoutAccelMode, Tag};
use alloc::{boxed::Box, collections::BTreeSet, sync::Arc, vec::Vec};
use lookup::{CachedLookup, ClassDef, Coverage, LookupCache};
use read_fonts::model::Tables;
use read_fonts::{
    tables::{
        gdef::{Gdef, MarkGlyphSets},
        gpos::{AnchorTable, DeviceOrVariationIndex, Gpos},
        gsub::{FeatureList, FeatureVariations, Gsub, ScriptList},
        layout::{
            Feature as LayoutFeature, FeatureLookups, LangSys, LookupConditionRecord,
            LookupVariationRecord, LookupVariations, Script as LayoutScript,
            SelectedFeatureVariations,
        },
        krnx::Krnx,
        lytx::Lytx,
        varc::CoverageTable,
        variations::{DeltaSetIndex, ItemVariationStore},
    },
    types::{F2Dot14, FixedSize, GlyphId},
    FontData, ReadError, TableProvider,
};
use yoke::{Yoke, Yokeable};

pub(crate) mod apply;
pub mod gpos;
pub mod gsub;
pub(crate) mod layout;
pub mod lookup;

#[cfg(test)]
#[path = "lookup_variations_tests.rs"]
mod lookup_variations_tests;
pub(crate) mod map;
pub(crate) mod shaper;

#[allow(unused_imports)]
use super::{aat, buffer, cache, set_digest, tag};
#[allow(unused_imports)]
use super::{clamp_i64_to_i32, Direction, Feature, GlyphInfo, Language, Mask, Script};

#[allow(dead_code)]
pub(crate) mod lookup_flags {
    pub const RIGHT_TO_LEFT: u16 = 0x0001;
    pub const IGNORE_BASE_GLYPHS: u16 = 0x0002;
    pub const IGNORE_LIGATURES: u16 = 0x0004;
    pub const IGNORE_MARKS: u16 = 0x0008;
    pub const IGNORE_FLAGS: u16 = 0x000E;
    pub const USE_MARK_FILTERING_SET: u16 = 0x0010;
    pub const MARK_ATTACHMENT_TYPE_MASK: u16 = 0xFF00;
}

pub struct OtCache {
    pub gsub: LookupCache,
    pub gpos: LookupCache,
    pub gdef_glyph_props_cache: Once<Box<MappingCache>>,
    tables: Option<Yoke<CachedTables<'static>, Arc<Tables>>>,
    pub(crate) has_gdef: bool,
    pub(crate) gsub_len: u32,
    pub(crate) gdef_len: u32,
}

const MARK_GLYPH_SET_PAGE_BITS: u32 = 512;

#[derive(Clone, Debug)]
pub enum MarkGlyphSetBitmap {
    Page { bias: u32, bits: [u64; 8] },
    Digest(SetDigest),
}

impl MarkGlyphSetBitmap {
    fn page_from_coverage(
        coverage: &CoverageTable,
        min_gid: u32,
        budget: &Budget,
    ) -> Result<Option<[u64; 8]>, Exhausted> {
        let mut bits = [0; 8];
        let mut add_glyph = |glyph: u32| {
            let biased = glyph.wrapping_sub(min_gid);
            *bits.get_mut((biased / 64) as usize)? |= 1 << (biased & 63);
            Some(())
        };

        match coverage {
            CoverageTable::Format1(table) => {
                budget.work(table.glyph_array().len())?;
                for glyph in table.glyph_array() {
                    if add_glyph(u32::from(glyph.get())).is_none() {
                        return Ok(None);
                    }
                }
            }
            CoverageTable::Format2(table) => {
                budget.work(table.range_records().len())?;
                for range in table.range_records() {
                    let start = u32::from(range.start_glyph_id());
                    let end = u32::from(range.end_glyph_id());
                    budget.work(end.saturating_sub(start) as usize + 1)?;
                    for glyph in start..=end {
                        if add_glyph(glyph).is_none() {
                            return Ok(None);
                        }
                    }
                }
            }
            CoverageTable::Format3(table) => {
                budget.work(table.glyph_array().len())?;
                for glyph in table.glyph_array() {
                    if add_glyph(glyph.get().to_u32()).is_none() {
                        return Ok(None);
                    }
                }
            }
            CoverageTable::Format4(table) => {
                budget.work(table.range_records().len())?;
                for range in table.range_records() {
                    let start = range.start_glyph_id().to_u32();
                    let end = range.end_glyph_id().to_u32();
                    budget.work(end.saturating_sub(start) as usize + 1)?;
                    for glyph in start..=end {
                        if add_glyph(glyph).is_none() {
                            return Ok(None);
                        }
                    }
                }
            }
        }
        Ok(Some(bits))
    }

    fn from_coverage(coverage: &CoverageTable, budget: &Budget) -> Result<Self, Exhausted> {
        let bounds = match coverage {
            CoverageTable::Format1(table) => table
                .glyph_array()
                .first()
                .zip(table.glyph_array().last())
                .map(|(min, max)| (u32::from(min.get()), u32::from(max.get()))),
            CoverageTable::Format2(table) => table
                .range_records()
                .first()
                .zip(table.range_records().last())
                .map(|(min, max)| {
                    (
                        u32::from(min.start_glyph_id()),
                        u32::from(max.end_glyph_id()),
                    )
                }),
            CoverageTable::Format3(table) => table
                .glyph_array()
                .first()
                .zip(table.glyph_array().last())
                .map(|(min, max)| (min.get().to_u32(), max.get().to_u32())),
            CoverageTable::Format4(table) => table
                .range_records()
                .first()
                .zip(table.range_records().last())
                .map(|(min, max)| (min.start_glyph_id().to_u32(), max.end_glyph_id().to_u32())),
        };

        if let Some((min_gid, max_gid)) = bounds {
            if max_gid.wrapping_sub(min_gid) < MARK_GLYPH_SET_PAGE_BITS {
                if let Some(bits) = Self::page_from_coverage(coverage, min_gid, budget)? {
                    return Ok(Self::Page {
                        bias: min_gid,
                        bits,
                    });
                }
            }
        }

        budget.work(match coverage {
            CoverageTable::Format1(table) => table.glyph_array().len(),
            CoverageTable::Format2(table) => table.range_records().len(),
            CoverageTable::Format3(table) => table.glyph_array().len(),
            CoverageTable::Format4(table) => table.range_records().len(),
        })?;
        Ok(Self::Digest(SetDigest::from_coverage(coverage)))
    }

    #[inline(always)]
    fn covers(&self, glyph_id: u32) -> Option<bool> {
        match self {
            Self::Page { bias, bits } => {
                let biased = glyph_id.wrapping_sub(*bias);
                Some(
                    biased < MARK_GLYPH_SET_PAGE_BITS
                        && bits[(biased / 64) as usize] & (1 << (biased & 63)) != 0,
                )
            }
            Self::Digest(digest) => (!digest.may_have(glyph_id)).then_some(false),
        }
    }
}

impl OtCache {
    pub(crate) fn tables(&self) -> &CachedTables<'_> {
        self.tables.as_ref().map_or(&EMPTY_TABLES, Yoke::get)
    }

    pub fn new(tables: Option<Arc<Tables>>) -> Self {
        let bytes = tables.as_deref().map_or(0, |tables| {
            [tables.gsub_data(), tables.gpos_data(), tables.gdef_data()]
                .into_iter()
                .flatten()
                .fold(0usize, |bytes, data| bytes.saturating_add(data.len()))
        });
        let budget = Arc::new(Budget::for_table_bytes(bytes));
        let cached = tables.clone().map(|tables| {
            Yoke::attach_to_cart(tables, |tables| CachedTables::new(tables, &budget))
        });
        let parsed: Option<&CachedTables> = cached.as_ref().map(Yoke::get);
        Self {
            // A missing table has no lookups.
            gsub: LookupCache::new(tables.clone(), true, budget.clone()),
            gpos: LookupCache::new(tables, false, budget.clone()),
            gdef_glyph_props_cache: Once::new(),
            has_gdef: parsed.is_some_and(|cached| cached.has_gdef),
            gsub_len: parsed.map_or(0, |cached| cached.gsub_len),
            gdef_len: parsed.map_or(0, |cached| cached.gdef_len),
            tables: cached,
        }
    }
}

/// The layout tables, parsed once and kept with the font tables.
#[derive(Yokeable)]
pub(crate) struct CachedTables<'a> {
    gsub: Option<Gsub<'a>>,
    gpos: Option<Gpos<'a>>,
    gsub_list_data: Option<FontData<'a>>,
    gpos_list_data: Option<FontData<'a>>,
    gdef: CachedGdef<'a>,
    lytx: Option<Lytx<'a>>,
    krnx: Option<Krnx<'a>>,
    /// Whether GDEF is used: present, and not one of the known broken ones.
    has_gdef: bool,
    gsub_len: u32,
    gdef_len: u32,
}

impl<'a> CachedTables<'a> {
    fn layout_table(&self, table_index: LayoutTableKind) -> Option<LayoutTable<'a>> {
        match table_index {
            LayoutTableKind::Gsub => self.gsub.clone().map(LayoutTable::Gsub),
            LayoutTableKind::Gpos => self.gpos.clone().map(LayoutTable::Gpos),
        }
    }

    fn layout_tables(&self) -> impl Iterator<Item = (LayoutTableKind, LayoutTable<'a>)> + '_ {
        LayoutTableKind::iter()
            .filter_map(move |idx| self.layout_table(idx).map(|table| (idx, table)))
    }

    const EMPTY: Self = Self {
        gsub: None,
        gpos: None,
        gsub_list_data: None,
        gpos_list_data: None,
        gdef: CachedGdef::EMPTY,
        lytx: None,
        krnx: None,
        has_gdef: false,
        gsub_len: 0,
        gdef_len: 0,
    };

    fn new(tables: &'a Tables, budget: &Budget) -> Self {
        let gsub = tables.gsub().ok();
        let gpos = tables.gpos().ok();
        let gsub_list_data = gsub
            .as_ref()
            .and_then(|g| g.lookup_list().ok().map(|l| l.offset_data()));
        let gpos_list_data = gpos
            .as_ref()
            .and_then(|g| g.lookup_list().ok().map(|l| l.offset_data()));
        let gdef = tables.gdef().ok();
        let lytx = tables.lytx().ok();
        let krnx = tables.krnx().ok();
        let len = |data: Option<FontData>| data.map_or(0, |data| data.len() as u32);
        let gsub_len = len(gsub.as_ref().map(|table| table.offset_data()));
        let gpos_len = len(gpos.as_ref().map(|table| table.offset_data()));
        let gdef_len = len(gdef.as_ref().map(|table| table.offset_data()));
        let gdef = gdef.filter(|_| !is_gdef_blocklisted(gdef_len, gsub_len, gpos_len));
        let skip_eager_mark_sets = lytx.as_ref().is_some_and(Lytx::has_gdef_mark_sets);
        Self {
            gsub,
            gpos,
            gsub_list_data,
            gpos_list_data,
            has_gdef: gdef.is_some(),
            gdef: gdef.map_or(CachedGdef::EMPTY, |gdef| {
                CachedGdef::new(&gdef, skip_eager_mark_sets, budget)
            }),
            lytx,
            krnx,
            gsub_len,
            gdef_len,
        }
    }
}

/// The parts of GDEF read while shaping.
#[derive(Yokeable)]
pub(crate) struct CachedGdef<'a> {
    classes: ClassDef<'a>,
    mark_classes: ClassDef<'a>,
    mark_sets: Vec<MarkSet<'a>>,
    mark_glyph_sets: Option<MarkGlyphSets<'a>>,
    var_store: Option<ItemVariationStore<'a>>,
}

impl<'a> CachedGdef<'a> {
    const EMPTY: Self = Self {
        classes: ClassDef::None,
        mark_classes: ClassDef::None,
        mark_sets: Vec::new(),
        mark_glyph_sets: None,
        var_store: None,
    };

    fn new(gdef: &Gdef<'a>, skip_eager_mark_sets: bool, budget: &Budget) -> Self {
        let class_def = |table: Option<Result<_, _>>| table.map_or(ClassDef::None, ClassDef::new);
        let mark_glyph_sets = gdef.mark_glyph_sets_def().and_then(Result::ok);
        let build_mark_sets = || -> Result<Vec<MarkSet<'a>>, Exhausted> {
            if skip_eager_mark_sets {
                return Ok(Vec::new());
            }
            let Some(sets) = &mark_glyph_sets else {
                return Ok(Vec::new());
            };
            let coverages = sets.coverages();
            budget.work(coverages.len())?;
            budget.alloc::<MarkSet>(coverages.len())?;
            let mut mark_sets = Vec::with_capacity(coverages.len());
            for coverage in coverages.iter() {
                mark_sets.push(MarkSet::new(coverage, budget)?);
            }
            Ok(mark_sets)
        };
        // An incomplete mark-set cache must not approve a filtering lookup.
        let mark_sets = build_mark_sets().unwrap_or_default();
        Self {
            classes: class_def(gdef.glyph_class_def()),
            mark_classes: class_def(gdef.mark_attach_class_def()),
            mark_sets,
            mark_glyph_sets,
            var_store: gdef.item_var_store().and_then(Result::ok),
        }
    }

    #[inline(never)]
    fn fallback_mark_set_covers(&self, set_index: u16, glyph_id: u32) -> bool {
        let Some(sets) = &self.mark_glyph_sets else {
            return false;
        };
        let Ok(cov) = sets.coverages().get(usize::from(set_index)) else {
            return false;
        };
        Coverage::new(Ok(cov)).covers(GlyphId::new(glyph_id))
    }
}

/// A mark glyph set, with a bitmap or digest that settles most queries.
struct MarkSet<'a> {
    bitmap: MarkGlyphSetBitmap,
    coverage: Coverage<'a>,
}

impl<'a> MarkSet<'a> {
    fn new(
        coverage: Result<CoverageTable<'a>, ReadError>,
        budget: &Budget,
    ) -> Result<Self, Exhausted> {
        let bitmap = match &coverage {
            Ok(coverage) => MarkGlyphSetBitmap::from_coverage(coverage, budget)?,
            Err(_) => MarkGlyphSetBitmap::Digest(SetDigest::default()),
        };
        Ok(Self {
            bitmap,
            coverage: Coverage::new(coverage),
        })
    }

    #[inline(never)]
    fn covers(&self, glyph_id: u32) -> bool {
        self.coverage.covers(GlyphId::new(glyph_id))
    }
}

#[derive(Clone)]
pub struct GsubTable<'a> {
    pub lookups: &'a LookupCache,
    pub mode: LayoutAccelMode,
}

impl layout::LayoutTable for GsubTable<'_> {
    const KIND: LayoutTableKind = LayoutTableKind::Gsub;
    const IN_PLACE: bool = false;

    fn get_if_cached(&self, index: u16) -> Option<Option<&CachedLookup<'_>>> {
        self.lookups.get_if_cached(index)
    }

    fn get_lookup(&self, index: u16) -> Option<&CachedLookup<'_>> {
        self.lookups.get_with_mode(index, self.mode)
    }
}

#[derive(Clone)]
pub struct GposTable<'a> {
    pub lookups: &'a LookupCache,
    pub mode: LayoutAccelMode,
}

impl layout::LayoutTable for GposTable<'_> {
    const KIND: LayoutTableKind = LayoutTableKind::Gpos;
    const IN_PLACE: bool = true;

    fn get_if_cached(&self, index: u16) -> Option<Option<&CachedLookup<'_>>> {
        self.lookups.get_if_cached(index)
    }

    fn get_lookup(&self, index: u16) -> Option<&CachedLookup<'_>> {
        self.lookups.get_with_mode(index, self.mode)
    }
}

/// The OpenType layout data of a font, borrowed from its layout cache.
#[derive(Clone)]
pub struct OtData<'a> {
    cache: &'a OtCache,
    pub(crate) tables: &'a CachedTables<'a>,
    /// The variation store, if the font is variable and has an instance.
    var_store: Option<&'a ItemVariationStore<'a>>,
    pub coords: &'a [F2Dot14],
    pub feature_variations: [Option<u32>; 2],
    /// Whether a layout table has lookup variations, which plans then
    /// resolve per feature at `coords`.
    pub has_lookup_variations: bool,
    pub(crate) layout_accel_mode: LayoutAccelMode,
}

static EMPTY_OT_CACHE: OtCache = OtCache {
    gsub: LookupCache::EMPTY,
    gpos: LookupCache::EMPTY,
    gdef_glyph_props_cache: Once::new(),
    tables: None,
    has_gdef: false,
    gsub_len: 0,
    gdef_len: 0,
};
pub(crate) static EMPTY_TABLES: CachedTables<'static> = CachedTables::EMPTY;

pub(crate) static EMPTY_OT_DATA: OtData<'static> = OtData {
    cache: &EMPTY_OT_CACHE,
    tables: &EMPTY_TABLES,
    var_store: None,
    coords: &[],
    feature_variations: [None; 2],
    has_lookup_variations: false,
    layout_accel_mode: LayoutAccelMode::Auto,
};

impl<'a> OtData<'a> {
    pub fn new(
        cache: &'a OtCache,
        coords: &'a [F2Dot14],
        variations: SelectedFeatureVariations,
    ) -> Self {
        let tables = cache.tables();
        Self {
            cache,
            tables,
            var_store: tables
                .gdef
                .var_store
                .as_ref()
                .filter(|_| !coords.is_empty()),
            coords,
            feature_variations: [variations.gsub, variations.gpos],
            has_lookup_variations: variations.has_lookup_variations,
            layout_accel_mode: LayoutAccelMode::Auto,
        }
    }

    pub(crate) fn set_layout_accel_mode(&mut self, mode: LayoutAccelMode) {
        self.layout_accel_mode = mode;
    }

    pub(crate) fn layout_accel_mode(&self) -> LayoutAccelMode {
        self.layout_accel_mode
    }

    #[inline(always)]
    pub(crate) fn lytx(&self) -> Option<&'a Lytx<'a>> {
        if matches!(
            self.layout_accel_mode,
            LayoutAccelMode::Baseline | LayoutAccelMode::FlatKern | LayoutAccelMode::FusedLatin
        ) {
            return None;
        }
        self.tables.lytx.as_ref()
    }

    #[inline(always)]
    pub(crate) fn krnx_for_flat_kern(&self) -> Option<Krnx<'a>> {
        if !matches!(
            self.layout_accel_mode,
            LayoutAccelMode::FlatKern
                | LayoutAccelMode::FusedLatin
                | LayoutAccelMode::LytxV2HybridFusedLatin(_)
        ) {
            return None;
        }
        let krnx = self.tables.krnx?;
        if !krnx.has_kern() {
            return None;
        }
        if krnx.has_var_deltas() && self.var_store.is_some() {
            return None;
        }
        Some(krnx)
    }

    #[inline(always)]
    pub(crate) fn krnx_for_fused_latin(&self) -> Option<Krnx<'a>> {
        if !matches!(
            self.layout_accel_mode,
            LayoutAccelMode::FusedLatin | LayoutAccelMode::LytxV2HybridFusedLatin(_)
        ) {
            return None;
        }
        let krnx = self.tables.krnx?;
        if !krnx.has_fused_latin() {
            return None;
        }
        if krnx.has_var_deltas() && self.var_store.is_some() {
            return None;
        }
        if self.has_lookup_variations {
            return None;
        }
        Some(krnx)
    }

    #[inline(always)]
    pub(crate) fn use_lytx_v2_subtables(&self, is_subst: bool) -> bool {
        if !matches!(
            self.layout_accel_mode,
            LayoutAccelMode::Auto | LayoutAccelMode::LytxV2Subtables
        ) {
            return false;
        }
        let Some(lytx) = self.tables.lytx.as_ref() else {
            return false;
        };
        if !lytx.has_subtable_v2() {
            return false;
        }
        if is_subst {
            lytx.has_gsub_digests() && self.tables.gsub_list_data.is_some()
        } else {
            lytx.has_gpos_digests() && self.tables.gpos_list_data.is_some()
        }
    }

    #[inline(always)]
    pub(crate) fn use_lytx_v3_fast(&self, is_subst: bool) -> bool {
        if !matches!(
            self.layout_accel_mode,
            LayoutAccelMode::Auto | LayoutAccelMode::LytxV3Fast
        ) {
            return false;
        }
        let Some(lytx) = self.tables.lytx.as_ref() else {
            return false;
        };
        if !lytx.has_fast_subtables_v3() {
            return false;
        }
        if is_subst {
            lytx.has_gsub_digests() && self.tables.gsub_list_data.is_some()
        } else {
            lytx.has_gpos_digests() && self.tables.gpos_list_data.is_some()
        }
    }

    /// Returns `Some((threshold, use_v3))` when a hybrid threshold mode is active
    /// and the required `LYTX` sections are present. Lookups with `subtable_count > threshold`
    /// execute zero-copy from mmap; lookups with `subtable_count <= threshold` use `LookupCache`.
    #[inline(always)]
    pub(crate) fn hybrid_zero_copy_threshold(&self, is_subst: bool) -> Option<(u16, bool)> {
        let (threshold, want_v3) = match self.layout_accel_mode {
            LayoutAccelMode::LytxV2Hybrid(t) | LayoutAccelMode::LytxV2HybridFusedLatin(t) => {
                (t, false)
            }
            LayoutAccelMode::LytxV3Hybrid(t) => (t, true),
            _ => return None,
        };
        let lytx = self.tables.lytx.as_ref()?;
        let has_table = if is_subst {
            lytx.has_gsub_digests() && self.tables.gsub_list_data.is_some()
        } else {
            lytx.has_gpos_digests() && self.tables.gpos_list_data.is_some()
        };
        if !has_table {
            return None;
        }
        if want_v3 && lytx.has_fast_subtables_v3() {
            Some((threshold, true))
        } else if lytx.has_subtable_v2() {
            Some((threshold, false))
        } else {
            None
        }
    }

    #[inline(always)]
    pub(crate) fn baked_lookup(
        &self,
        is_subst: bool,
        index: u16,
    ) -> Option<(Lytx<'a>, FontData<'a>, read_fonts::tables::lytx::BakedLookup)> {
        let lytx = self.tables.lytx?;
        let list_data = if is_subst {
            self.tables.gsub_list_data?
        } else {
            self.tables.gpos_list_data?
        };
        let baked = lytx.lookup(is_subst, index)?;
        Some((lytx, list_data, baked))
    }

    pub(crate) fn would_apply_lookup(
        &self,
        lookup_index: u16,
        ctx: &apply::WouldApplyContext,
    ) -> bool {
        if self.use_lytx_v3_fast(true) {
            if let Some((lytx, list_data, baked)) = self.baked_lookup(true, lookup_index) {
                return lookup::fast_v3::would_apply_v3(lytx, list_data, baked, ctx)
                    == Some(true);
            }
            return false;
        }
        if self.use_lytx_v2_subtables(true) {
            if let Some((lytx, list_data, baked)) = self.baked_lookup(true, lookup_index) {
                return lookup::baked::would_apply_baked(lytx, list_data, baked, ctx)
                    == Some(true);
            }
            return false;
        }
        if let Some((threshold, _use_v3)) = self.hybrid_zero_copy_threshold(true) {
            if let Some((lytx, list_data, baked)) = self.baked_lookup(true, lookup_index) {
                if baked.subtable_count > threshold {
                    return lookup::baked::would_apply_baked(lytx, list_data, baked, ctx)
                        == Some(true);
                }
            }
        }
        self.lookup(LayoutTableKind::Gsub, lookup_index)
            .is_some_and(|lookup| lookup.would_apply(ctx) == Some(true))
    }

    pub fn gsub(&self) -> Option<GsubTable<'a>> {
        self.tables.gsub.is_some().then_some(GsubTable {
            lookups: &self.cache.gsub,
            mode: self.layout_accel_mode,
        })
    }

    pub fn gpos(&self) -> Option<GposTable<'a>> {
        self.tables.gpos.is_some().then_some(GposTable {
            lookups: &self.cache.gpos,
            mode: self.layout_accel_mode,
        })
    }

    /// The variation store, if the font is variable and has an instance.
    pub fn var_store(&self) -> Option<&'a ItemVariationStore<'a>> {
        self.var_store
    }

    pub(crate) fn layout_table(&self, table_index: LayoutTableKind) -> Option<LayoutTable<'a>> {
        self.tables.layout_table(table_index)
    }

    pub(crate) fn layout_tables(
        &self,
    ) -> impl Iterator<Item = (LayoutTableKind, LayoutTable<'a>)> + '_ {
        self.tables.layout_tables()
    }

    pub fn has_glyph_classes(&self) -> bool {
        if let Some(lytx) = self.lytx() {
            if lytx.has_gdef() {
                return lytx.has_gdef_glyph_classes();
            }
        }
        !self.tables.gdef.classes.is_none()
    }

    pub fn glyph_class(&self, glyph_id: u32) -> u16 {
        self.tables.gdef.classes.get(GlyphId::new(glyph_id)) as u16
    }

    pub fn glyph_mark_attachment_class(&self, glyph_id: u32) -> u16 {
        // Glyph props keep only the low bits, as in HarfBuzz.
        self.tables.gdef.mark_classes.get(GlyphId::new(glyph_id)) as u16
    }

    pub(crate) fn glyph_props(&self, glyph: GlyphId) -> u16 {
        let glyph = glyph.to_u32();

        if let Some(lytx) = self.lytx() {
            if lytx.has_gdef_props() {
                return lytx.gdef_glyph_props(glyph);
            }
        }

        let cache = self
            .cache
            .gdef_glyph_props_cache
            .get_or_init(|| Box::new(MappingCache::new()));
        if let Some(props) = cache.get(glyph) {
            return props as u16;
        }

        let props = match self.glyph_class(glyph) {
            1 => GlyphPropsFlags::BASE_GLYPH.bits(),
            2 => GlyphPropsFlags::LIGATURE.bits(),
            3 => {
                let class = self.glyph_mark_attachment_class(glyph);
                (class << 8) | GlyphPropsFlags::MARK.bits()
            }
            _ => 0,
        };

        cache.set(glyph, props as u32);

        props
    }

    #[inline(always)]
    pub fn is_mark_glyph(&self, glyph_id: u32, set_index: u16) -> bool {
        if let Some(lytx) = self.lytx() {
            if lytx.has_gdef_mark_sets() {
                return match lytx.mark_set_covers(set_index, glyph_id) {
                    Some(b) => b,
                    None => self
                        .tables
                        .gdef
                        .fallback_mark_set_covers(set_index, glyph_id),
                };
            }
        }
        if !self.tables.gdef.mark_sets.is_empty() {
            self.tables
                .gdef
                .mark_sets
                .get(set_index as usize)
                .is_some_and(|set| {
                    set.bitmap
                        .covers(glyph_id)
                        .unwrap_or_else(|| set.covers(glyph_id))
                })
        } else {
            self.tables
                .gdef
                .fallback_mark_set_covers(set_index, glyph_id)
        }
    }

    pub fn lookup(
        &self,
        table_index: LayoutTableKind,
        lookup_index: u16,
    ) -> Option<&'a CachedLookup<'a>> {
        // A missing table has no lookups.
        if table_index == LayoutTableKind::Gsub {
            self.cache
                .gsub
                .get_with_mode(lookup_index, self.layout_accel_mode)
        } else {
            self.cache
                .gpos
                .get_with_mode(lookup_index, self.layout_accel_mode)
        }
    }

    /// Computes the delta of a variation index at `coords`, charging the
    /// work to `max_ops`. Returns `None` once that budget is spent.
    ///
    /// A delta walks every region index of its delta set, evaluating the
    /// named region over every axis, and a set may list 65535 indices that
    /// all name the same region. Left uncharged, a lookup application that
    /// costs one operation could do that walk four times over.
    ///
    /// HarfBuzz charges nothing here: its per-font region scalar cache
    /// (`hb_scalar_cache_t`, passed to the apply context as
    /// `var_store_cache`) evaluates each region over the axes at most once,
    /// so a delta costs a step per region index, which the table's size
    /// bounds. HarfRust evaluates every region afresh, so it charges the
    /// region-by-axis walk instead, until it caches region scalars too.
    pub(super) fn compute_delta(&self, index: DeltaSetIndex, max_ops: &mut i32) -> Option<f32> {
        const AXIS_STEPS_PER_OP: u32 = 64;
        let Some(store) = self.var_store() else {
            return Some(0.0);
        };
        let regions = store
            .item_variation_data()
            .get(usize::from(index.outer))
            .and_then(Result::ok)
            .map_or(0, |data| data.region_indexes().len() as u32);
        let axes = store
            .variation_region_list()
            .map_or(0, |list| u32::from(list.axis_count()));
        // Both counts are 16-bit, so the product fits a u32 and the
        // quotient an i32.
        let ops = regions * axes.max(1) / AXIS_STEPS_PER_OP;
        *max_ops = max_ops.saturating_sub(ops as i32);
        if *max_ops < 0 {
            return None;
        }
        // Keep the delta fractional; the caller rounds once when scaling.
        let delta = store.compute_delta(index, self.coords).unwrap_or_default();
        Some(delta.to_f64() as f32)
    }

    /// Resolves an anchor at `coords`, charging its deltas to `max_ops`.
    /// Returns `None` once that budget is spent.
    pub(super) fn resolve_anchor(
        &self,
        anchor: &AnchorTable,
        max_ops: &mut i32,
    ) -> Option<(f32, f32)> {
        let mut x = anchor.x_coordinate() as f32;
        let mut y = anchor.y_coordinate() as f32;
        if self.var_store().is_some() {
            // Keep the delta fractional; the caller rounds once when scaling,
            // matching HarfBuzz's Anchor::get_anchor.
            let mut delta = |val: Option<Result<DeviceOrVariationIndex<'_>, ReadError>>| match val {
                Some(Ok(DeviceOrVariationIndex::VariationIndex(varix))) => self.compute_delta(
                    DeltaSetIndex {
                        outer: varix.delta_set_outer_index(),
                        inner: varix.delta_set_inner_index(),
                    },
                    max_ops,
                ),
                _ => Some(0.0),
            };
            x += delta(anchor.x_device())?;
            y += delta(anchor.y_device())?;
        }
        Some((x, y))
    }
}

pub enum LayoutTable<'a> {
    Gsub(Gsub<'a>),
    Gpos(Gpos<'a>),
}

impl<'a> LayoutTable<'a> {
    fn script_list(&self) -> Option<ScriptList<'a>> {
        match self {
            Self::Gsub(gsub) => gsub.script_list().ok(),
            Self::Gpos(gpos) => gpos.script_list().ok(),
        }
    }

    fn feature_list(&self) -> Option<FeatureList<'a>> {
        match self {
            Self::Gsub(gsub) => gsub.feature_list().ok(),
            Self::Gpos(gpos) => gpos.feature_list().ok(),
        }
    }

    /// The table's lookup variations, if it has any.
    pub(crate) fn lookup_variations(&self) -> Option<LookupVariations<'a>> {
        self.feature_variations()?.lookup_variations()
    }

    /// The most lookup indices the lookup variations of a feature can add:
    /// the total length of its distinct lookup index lists.
    ///
    /// Each list is counted once, as when the variations are applied, but
    /// lists at different offsets may overlap, so the total is not bounded
    /// by the size of the table.
    pub(crate) fn lookup_variation_len(&self, feature_index: u16) -> usize {
        let Some(table) = self.feature_lookups(feature_index) else {
            return 0;
        };
        let mut offsets = BTreeSet::new();
        table
            .lookup_condition_records()
            .iter()
            .filter(|record| offsets.insert(record.lookup_index_list_offset().to_u32()))
            .filter_map(|record| record.lookup_index_list(table.offset_data()).ok())
            .fold(0, |len: usize, list| {
                len.saturating_add(usize::from(list.lookup_index_count()))
            })
    }

    /// The conditional lookups of a feature, if it has readable ones.
    fn feature_lookups(&self, feature_index: u16) -> Option<FeatureLookups<'a>> {
        let variations = self.feature_variations()?;
        let records = variations.lookup_variation_records()?;
        let index = records
            .binary_search_by_key(&feature_index, LookupVariationRecord::feature_index)
            .ok()?;
        let table = records[index]
            .feature_lookups(variations.offset_data())
            .ok()?;
        // Checked before the records are read, whose range the generated
        // code computes without checking for overflow.
        let records_end = usize::try_from(table.lookup_condition_count())
            .ok()?
            .checked_mul(LookupConditionRecord::RAW_BYTE_LEN)?
            .checked_add(table.lookup_condition_count_byte_range().end)?;
        (records_end <= table.offset_data().len()).then_some(table)
    }

    fn feature_variations(&self) -> Option<FeatureVariations<'a>> {
        match self {
            Self::Gsub(gsub) => gsub.feature_variations(),
            Self::Gpos(gpos) => gpos.feature_variations(),
        }
        .transpose()
        .ok()
        .flatten()
    }

    fn script(&self, index: u16) -> Option<LayoutScript<'a>> {
        self.script_list()?
            .get(index)
            .ok()
            .map(|script| script.element)
    }

    fn langsys_index(&self, script_index: u16, tag: Tag) -> Option<u16> {
        let script = self.script(script_index)?;
        script.lang_sys_index_for_tag(tag)
    }

    fn langsys(&self, script_index: u16, langsys_index: Option<u16>) -> Option<LangSys<'a>> {
        let script = self.script(script_index)?;
        if let Some(index) = langsys_index {
            let record = script.lang_sys_records().get(index as usize)?;
            record.lang_sys(script.offset_data()).ok()
        } else {
            script.default_lang_sys().transpose().ok().flatten()
        }
    }

    pub(crate) fn feature(&self, index: u16) -> Option<LayoutFeature<'a>> {
        self.feature_list()?
            .get(index)
            .ok()
            .map(|feature| feature.element)
    }

    fn feature_tag(&self, index: u16) -> Option<Tag> {
        self.feature_list()?
            .get(index)
            .ok()
            .map(|feature| feature.tag)
    }

    pub(crate) fn feature_substitution(
        &self,
        variation_index: u32,
        feature_index: u16,
    ) -> Option<LayoutFeature<'a>> {
        let feature_variations = self.feature_variations()?;
        let record = feature_variations
            .feature_variation_records()
            .get(variation_index as usize)?;
        let subst_table = record
            .feature_table_substitution(feature_variations.offset_data())?
            .ok()?;
        let subst_records = subst_table.substitutions();
        // HarfBuzz reads the records in order, so the first applies if several
        // substitute a feature.
        let first = subst_records.partition_point(|subst| subst.feature_index() < feature_index);
        subst_records
            .get(first)
            .filter(|subst| subst.feature_index() == feature_index)?
            .alternate_feature(subst_table.offset_data())
            .ok()
    }

    pub(crate) fn feature_index(&self, tag: Tag) -> Option<u16> {
        let list = self.feature_list()?;
        for (index, feature) in list.feature_records().iter().enumerate() {
            if feature.feature_tag() == tag {
                return Some(index as u16);
            }
        }
        None
    }

    pub(crate) fn lookup_count(&self) -> u16 {
        match self {
            Self::Gsub(gsub) => gsub
                .lookup_list()
                .map(|list| list.lookup_count())
                .unwrap_or_default(),
            Self::Gpos(gpos) => gpos
                .lookup_list()
                .map(|list| list.lookup_count())
                .unwrap_or_default(),
        }
    }

    // hb_ot_layout_table_select_script
    /// Returns true + index and tag of the first found script tag in the given GSUB or GPOS table
    /// or false + index and tag if falling back to a default script.
    pub(crate) fn select_script(&self, script_tags: &[Tag]) -> Option<(bool, u16, Tag)> {
        let selected = self.script_list()?.select(script_tags)?;
        Some((!selected.is_fallback, selected.index, selected.tag))
    }

    // hb_ot_layout_script_select_language
    /// Returns the index of the first found language tag in the given GSUB or GPOS table,
    /// underneath the specified script index.
    pub(crate) fn select_script_language(
        &self,
        script_index: u16,
        lang_tags: &[Tag],
    ) -> Option<u16> {
        for &tag in lang_tags {
            if let Some(index) = self.langsys_index(script_index, tag) {
                return Some(index);
            }
        }

        // try finding 'dflt'
        if let Some(index) = self.langsys_index(script_index, Tag::default_language()) {
            return Some(index);
        }

        None
    }

    // hb_ot_layout_language_get_required_feature
    /// Returns the index and tag of a required feature in the given GSUB or GPOS table,
    /// underneath the specified script and language.
    pub(crate) fn get_required_language_feature(
        &self,
        script_index: u16,
        lang_index: Option<u16>,
    ) -> Option<(u16, Tag)> {
        let sys = self.langsys(script_index, lang_index)?;
        let idx = sys.required_feature_index();
        if idx == 0xFFFF {
            return None;
        }
        let tag = self.feature_tag(idx)?;
        Some((idx, tag))
    }

    // hb_ot_layout_language_find_feature
    /// Returns the index of a given feature tag in the given GSUB or GPOS table,
    /// underneath the specified script and language.
    pub(crate) fn find_language_feature(
        &self,
        script_index: u16,
        lang_index: Option<u16>,
        feature_tag: Tag,
    ) -> Option<u16> {
        self.langsys(script_index, lang_index)?
            .feature_index_for_tag(&self.feature_list()?, feature_tag)
    }

    /// Returns the index and tag of each feature underneath the specified
    /// script and language, in the order [`Self::find_language_feature`]
    /// searches them. Indices beyond the feature list are skipped, as the
    /// search skips them.
    pub(crate) fn language_features(
        &self,
        script_index: u16,
        lang_index: Option<u16>,
    ) -> impl Iterator<Item = (u16, Tag)> + 'a {
        let indices = self
            .langsys(script_index, lang_index)
            .map(|sys| sys.feature_indices())
            .unwrap_or_default();
        let records = self
            .feature_list()
            .map(|list| list.feature_records())
            .unwrap_or_default();
        indices.iter().filter_map(move |index| {
            let index = index.get();
            Some((index, records.get(usize::from(index))?.feature_tag()))
        })
    }
}

use crate::algs::HB_CODEPOINT_ENCODE3 as encode3;

/// Blocklist specific broken GDEF tables identified by the combination of
/// GDEF, GSUB, and GPOS table lengths. Nuke the GDEF tables to avoid
/// unwanted width-zeroing.
///
/// In certain versions of Times New Roman Italic and Bold Italic,
/// ASCII double quotation mark U+0022 has wrong glyph class 3 (mark)
/// in GDEF. Many versions of Tahoma have bad GDEF tables that
/// incorrectly classify some spacing marks such as certain IPA
/// symbols as glyph class 3. So do older versions of Microsoft
/// Himalaya, and the version of Cantarell shipped by Ubuntu 16.04.
///
/// See https://lists.freedesktop.org/archives/harfbuzz/2016-February/005489.html
///     https://bugzilla.mozilla.org/show_bug.cgi?id=1279925
///     https://bugzilla.mozilla.org/show_bug.cgi?id=1279693
///     https://bugzilla.mozilla.org/show_bug.cgi?id=1279875
///
/// Upstream: hb-ot-layout.cc OT::GDEF::is_blocklisted
fn is_gdef_blocklisted(gdef_len: u32, gsub_len: u32, gpos_len: u32) -> bool {
    const BLOCKLIST: &[u64] = &[
        // Windows 7? timesi.ttf
        encode3(442, 2874, 42038),
        // Windows 7? timesbi.ttf
        encode3(430, 2874, 40662),
        // Windows 7 timesi.ttf
        encode3(442, 2874, 39116),
        // Windows 7 timesbi.ttf
        encode3(430, 2874, 39374),
        // OS X 10.11.3 Times New Roman Italic.ttf
        encode3(490, 3046, 41638),
        // OS X 10.11.3 Times New Roman Bold Italic.ttf
        encode3(478, 3046, 41902),
        // tahoma.ttf from Windows 8
        encode3(898, 12554, 46470),
        // tahomabd.ttf from Windows 8
        encode3(910, 12566, 47732),
        // tahoma.ttf from Windows 8.1
        encode3(928, 23298, 59332),
        // tahomabd.ttf from Windows 8.1
        encode3(940, 23310, 60732),
        // tahoma.ttf v6.04 from Windows 8.1 x64
        encode3(964, 23836, 60072),
        // tahomabd.ttf v6.04 from Windows 8.1 x64
        encode3(976, 23832, 61456),
        // tahoma.ttf from Windows 10
        encode3(994, 24474, 60336),
        // tahomabd.ttf from Windows 10
        encode3(1006, 24470, 61740),
        // tahoma.ttf v6.91 from Windows 10 x64
        encode3(1006, 24576, 61346),
        // tahomabd.ttf v6.91 from Windows 10 x64
        encode3(1018, 24572, 62828),
        // tahoma.ttf from Windows 10 AU
        encode3(1006, 24576, 61352),
        // tahomabd.ttf from Windows 10 AU
        encode3(1018, 24572, 62834),
        // Tahoma.ttf from Mac OS X 10.9
        encode3(832, 7324, 47162),
        // Tahoma Bold.ttf from Mac OS X 10.9
        encode3(844, 7302, 45474),
        // himalaya.ttf from Windows 7
        encode3(180, 13054, 7254),
        // himalaya.ttf from Windows 8
        encode3(192, 12638, 7254),
        // himalaya.ttf from Windows 8.1
        encode3(192, 12690, 7254),
        // cantarell-fonts-0.0.21 Cantarell-Regular.otf / Cantarell-Oblique.otf
        encode3(188, 248, 3852),
        // cantarell-fonts-0.0.21 Cantarell-Bold.otf / Cantarell-Bold-Oblique.otf
        encode3(188, 264, 3426),
        // padauk-2.80/Padauk.ttf RHEL 7.2
        encode3(1058, 47032, 11818),
        // padauk-2.80/Padauk-Bold.ttf RHEL 7.2
        encode3(1046, 47030, 12600),
        // padauk-2.80/Padauk.ttf Ubuntu 16.04
        encode3(1058, 71796, 16770),
        // padauk-2.80/Padauk-Bold.ttf Ubuntu 16.04
        encode3(1046, 71790, 17862),
        // padauk-2.80/Padauk-book.ttf
        encode3(1046, 71788, 17112),
        // padauk-2.80/Padauk-bookbold.ttf
        encode3(1058, 71794, 17514),
        // padauk-3.0/Padauk-book.ttf
        encode3(1330, 109_904, 57938),
        // padauk-3.0/Padauk-bookbold.ttf
        encode3(1330, 109_904, 58972),
        // Padauk.ttf "Version 2.5", https://crbug.com/681813
        encode3(1004, 59092, 14836),
        // Courier New.ttf from macOS 15
        encode3(588, 5078, 14418),
        // Courier New Bold.ttf from macOS 15
        encode3(588, 5078, 14238),
        // cour.ttf from Windows 10
        encode3(894, 17162, 33960),
        // courbd.ttf from Windows 10
        encode3(894, 17154, 34472),
        // cour.ttf from Windows 8.1
        encode3(816, 7868, 17052),
        // courbd.ttf from Windows 8.1
        encode3(816, 7868, 17138),
    ];
    let key = encode3(gdef_len, gsub_len, gpos_len);
    BLOCKLIST.contains(&key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use read_fonts::FontRead;

    #[test]
    fn exhausted_mark_sets_are_discarded_together() {
        // GDEF 1.2, with two mark-set offsets aliasing one coverage.
        let words: [u16; 16] = [1, 2, 0, 0, 0, 0, 14, 1, 2, 0, 12, 0, 12, 1, 1, 42];
        let data: Vec<_> = words.into_iter().flat_map(u16::to_be_bytes).collect();
        let gdef = Gdef::read(FontData::new(&data)).unwrap();
        let cache = CachedGdef::new(&gdef, false, &Budget::new(4, 1024));
        assert_eq!(cache.mark_sets.len(), 2);
        assert!(cache.mark_sets.iter().all(|set| set.covers(42)));

        // Exhaustion while building the second set must discard the first.
        let cache = CachedGdef::new(&gdef, false, &Budget::new(3, 1024));
        assert!(cache.mark_sets.is_empty());
        let cache = CachedGdef::new(&gdef, false, &Budget::new(4, 0));
        assert!(cache.mark_sets.is_empty());
    }

    #[cfg(feature = "std")]
    fn inject_sfnt_table(font_bytes: &[u8], tag: [u8; 4], payload: &[u8]) -> Vec<u8> {
        use read_fonts::FontRef;
        let font_ref = FontRef::new(font_bytes).unwrap();
        let mut tables: Vec<([u8; 4], Vec<u8>)> = font_ref
            .table_directory
            .table_records()
            .iter()
            .filter(|r| r.tag().into_bytes() != tag)
            .map(|r| {
                let data = font_ref.data_for_tag(r.tag()).unwrap().as_bytes().to_vec();
                (r.tag().into_bytes(), data)
            })
            .collect();
        tables.push((tag, payload.to_vec()));
        tables.sort_by_key(|(t, _)| *t);

        let num_tables = tables.len() as u16;
        let mut search_range = 16u16;
        let mut entry_selector = 0u16;
        while search_range * 2 <= num_tables * 16 {
            search_range *= 2;
            entry_selector += 1;
        }
        let range_shift = num_tables * 16 - search_range;

        let header_len = 12 + tables.len() * 16;
        let mut out = Vec::new();
        out.extend_from_slice(&font_bytes[0..4]); // sfntVersion
        out.extend_from_slice(&num_tables.to_be_bytes());
        out.extend_from_slice(&search_range.to_be_bytes());
        out.extend_from_slice(&entry_selector.to_be_bytes());
        out.extend_from_slice(&range_shift.to_be_bytes());
        out.resize(header_len, 0);

        let mut dir_pos = 12;
        for (t, data) in tables {
            while out.len() % 4 != 0 {
                out.push(0);
            }
            let offset = out.len() as u32;
            let len = data.len() as u32;
            let checksum = read_fonts::tables::compute_checksum(&data);
            out[dir_pos..dir_pos + 4].copy_from_slice(&t);
            out[dir_pos + 4..dir_pos + 8].copy_from_slice(&checksum.to_be_bytes());
            out[dir_pos + 8..dir_pos + 12].copy_from_slice(&offset.to_be_bytes());
            out[dir_pos + 12..dir_pos + 16].copy_from_slice(&len.to_be_bytes());
            dir_pos += 16;
            out.extend_from_slice(&data);
        }
        while out.len() % 4 != 0 {
            out.push(0);
        }
        out
    }

    #[cfg(feature = "std")]
    fn shape_snapshot(font_bytes: &[u8], mode: LayoutAccelMode, text: &str) -> Vec<(u32, u32, i32, i32, i32, i32)> {
        let font = crate::Font::new(font_bytes.to_vec(), 0).unwrap();
        let shaper = crate::ShaperFont::new(&font).with_layout_accel_mode(mode);
        let mut buf = crate::Buffer::new();
        buf.push_str(text);
        buf.guess_segment_properties();
        crate::shape(&shaper, &mut buf, crate::ShapeOptions::default()).unwrap();
        buf.glyph_infos()
            .iter()
            .zip(buf.glyph_positions())
            .map(|(i, p)| {
                (
                    i.glyph_id,
                    i.cluster,
                    p.x_advance,
                    p.y_advance,
                    p.x_offset,
                    p.y_offset,
                )
            })
            .collect()
    }

    #[cfg(feature = "std")]
    #[test]
    fn lytx_malformed_table_falls_back_cleanly_and_modes_match() {
        let base_bytes =
            include_bytes!("../../tests/fonts/rb_custom/PT_Sans-Caption-Web-Regular.ttf");
        let text = "AVATAR Waveoffice fi fl 12345";
        let expected = shape_snapshot(base_bytes, LayoutAccelMode::Baseline, text);
        assert!(!expected.is_empty());

        // Malformed LYTX table (bad magic / truncated) must be rejected cleanly and fall back.
        let bad_lytx = vec![0xDE, 0xAD, 0xBE, 0xEF, 0, 1, 0, 0];
        let bad_font = inject_sfnt_table(base_bytes, *b"LYTX", &bad_lytx);
        for mode in [
            LayoutAccelMode::Auto,
            LayoutAccelMode::Baseline,
            LayoutAccelMode::LytxDigestsAndGdef,
            LayoutAccelMode::LytxFull,
            LayoutAccelMode::LytxV2Subtables,
        ] {
            let actual = shape_snapshot(&bad_font, mode, text);
            assert_eq!(actual, expected, "mismatch for malformed LYTX in mode {mode:?}");
        }

        // Malformed LYTX v2 table (corrupt Section 4 aux count) must also fall back cleanly.
        let mut bad_v2 = vec![0u8; read_fonts::tables::lytx::LYTX_HEADER_V2_LEN + 16];
        bad_v2[0..4].copy_from_slice(&read_fonts::tables::lytx::LYTX_MAGIC.to_le_bytes());
        bad_v2[4..6].copy_from_slice(&read_fonts::tables::lytx::LYTX_VERSION_2.to_le_bytes());
        bad_v2[6..8].copy_from_slice(
            &read_fonts::tables::lytx::LYTX_FLAG_HAS_SUBTABLE_V2.to_le_bytes(),
        );
        bad_v2[48..52].copy_from_slice(&(read_fonts::tables::lytx::LYTX_HEADER_V2_LEN as u32).to_le_bytes());
        // Claim 99 gsub aux entries when gsub_subtable_count == 0
        bad_v2[64..68].copy_from_slice(&99u32.to_le_bytes());
        let bad_v2_font = inject_sfnt_table(base_bytes, *b"LYTX", &bad_v2);
        assert!(crate::Font::new(bad_v2_font.clone(), 0).unwrap().tables().lytx().is_err());
        assert_eq!(
            shape_snapshot(&bad_v2_font, LayoutAccelMode::LytxV2Subtables, text),
            expected
        );

        // Valid minimal LYTX table with baked GDEF props must parse cleanly and match Baseline.
        let base_font = crate::Font::new(base_bytes.to_vec(), 0).unwrap();
        let base_shaper = crate::ShaperFont::new(&base_font);
        let num_glyphs = u32::from(base_font.tables().maxp().unwrap().num_glyphs());
        let mut props = Vec::with_capacity(num_glyphs as usize);
        for gid in 0..num_glyphs {
            props.push(base_shaper.layout().ot.glyph_props(GlyphId::new(gid)));
        }
        while props.last() == Some(&0) {
            props.pop();
        }
        let mut lytx_bytes = vec![0u8; read_fonts::tables::lytx::LYTX_HEADER_LEN];
        let gdef_props_off = lytx_bytes.len() as u32;
        lytx_bytes.extend_from_slice(&(props.len() as u32).to_le_bytes());
        lytx_bytes.extend_from_slice(&0u32.to_le_bytes());
        for p in &props {
            lytx_bytes.extend_from_slice(&p.to_le_bytes());
        }
        while lytx_bytes.len() % 8 != 0 {
            lytx_bytes.push(0);
        }
        lytx_bytes[0..4].copy_from_slice(&read_fonts::tables::lytx::LYTX_MAGIC.to_le_bytes());
        lytx_bytes[4..6].copy_from_slice(&read_fonts::tables::lytx::LYTX_VERSION.to_le_bytes());
        lytx_bytes[6..8]
            .copy_from_slice(&read_fonts::tables::lytx::LYTX_FLAG_HAS_GDEF.to_le_bytes());
        lytx_bytes[8..12].copy_from_slice(&num_glyphs.to_le_bytes());
        lytx_bytes[12..16].copy_from_slice(&gdef_props_off.to_le_bytes());
        let gdef_flags = if base_shaper.layout().ot.has_glyph_classes() {
            read_fonts::tables::lytx::LYTX_GDEF_FLAG_HAS_GLYPH_CLASSES
        } else {
            0
        };
        lytx_bytes[32..36].copy_from_slice(&gdef_flags.to_le_bytes());

        let lytx_font = inject_sfnt_table(base_bytes, *b"LYTX", &lytx_bytes);
        let parsed = crate::Font::new(lytx_font.clone(), 0).unwrap();
        assert!(parsed.tables().lytx().is_ok());
        for mode in [
            LayoutAccelMode::Auto,
            LayoutAccelMode::Baseline,
            LayoutAccelMode::LytxDigestsAndGdef,
            LayoutAccelMode::LytxFull,
            LayoutAccelMode::LytxV2Subtables,
        ] {
            let actual = shape_snapshot(&lytx_font, mode, text);
            assert_eq!(actual, expected, "mismatch for valid LYTX in mode {mode:?}");
        }
    }
}
