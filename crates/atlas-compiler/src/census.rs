use std::collections::BTreeMap;

use atlas_format::caps::CorpusCensus;
use atlas_format::manifest::DictMeta;
use atlas_format::records::{
    AcousticBrainzRecord, AlbumRecord, BarcodeRecord, CdStubRecord, DiscIdRecord,
    GidRedirectRecord, MuziekwebRecord, PersonRecord, RedirectRecord, TitleRecord,
};
use serde::{Deserialize, Serialize};

/// Exact per-namespace size, percentile, record, and overflow telemetry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NamespaceStats {
    pub ns_id: u16,
    pub ns_path: String,
    pub n_shards: u32,
    pub non_empty_shards: u32,
    pub record_count: u64,
    pub total_raw_bytes: u64,
    pub total_wire_bytes: u64,
    pub overflow_single: u64,
    pub overflow_chunked: u64,
    pub overflow_wire_bytes: u64,
    pub p50_wire_bytes: usize,
    pub p95_wire_bytes: usize,
    pub p99_wire_bytes: usize,
    pub max_wire_bytes: usize,
    pub max_raw_bytes: usize,
    pub dict: Option<DictMeta>,
    pub elapsed_secs: f64,
}

/// Telemetry for `id/dur_ds` `tc == 3` inclusion vs `tc >= 4` baseline.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DurDsTelemetry {
    pub tc3_cell_count: u64,
    pub tc3_entry_count: u64,
    pub tc3_max_cell_occupancy: usize,
    pub tc3_raw_bytes: u64,
    pub tc4_plus_cell_count: u64,
    pub tc4_plus_entry_count: u64,
    pub tc4_plus_raw_bytes: u64,
    pub tc3_wire_bytes_delta: i64,
}

/// Full compile-time telemetry and publish-gate census written to `v1/{gen}/census.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BuildCensusReport {
    pub generation_id: String,
    pub created_at_unix: i64,
    pub corpus_census: CorpusCensus,
    pub max_discography_untruncated: usize,
    pub truncated_discography_lists: u64,
    pub filtered_overlong_urls: u64,
    pub filtered_disallowed_urls: u64,
    pub input_lockfile: BTreeMap<String, String>,
    pub headroom_gate_passed: bool,
    pub headroom_violations: Vec<String>,
    pub namespaces: BTreeMap<String, NamespaceStats>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dur_ds_telemetry: Option<DurDsTelemetry>,
    pub stage_timings_secs: BTreeMap<String, f64>,
    pub total_elapsed_secs: f64,
    pub peak_rss_kb: Option<u64>,
    pub total_blobs: usize,
}

/// Compute `(p50, p95, p99, max)` over a slice of shard byte lengths.
pub fn wire_percentiles(sizes: &[usize]) -> (usize, usize, usize, usize) {
    if sizes.is_empty() {
        return (0, 0, 0, 0);
    }
    let mut sorted = sizes.to_vec();
    sorted.sort_unstable();
    let n = sorted.len();
    let p50 = sorted[n / 2];
    let p95 = sorted[(n.saturating_sub(1)) * 95 / 100];
    let p99 = sorted[(n.saturating_sub(1)) * 99 / 100];
    let max = sorted[n - 1];
    (p50, p95, p99, max)
}

#[inline]
pub fn observe_str(census: &mut CorpusCensus, s: &str) {
    census.max_string_bytes_untruncated = census.max_string_bytes_untruncated.max(s.len());
}

#[inline]
pub fn observe_opt_str(census: &mut CorpusCensus, s: Option<&str>) {
    if let Some(v) = s {
        observe_str(census, v);
    }
}

#[inline]
pub fn observe_url(census: &mut CorpusCensus, url: &str) {
    census.max_url_bytes_untruncated = census.max_url_bytes_untruncated.max(url.len());
}

/// Record exact structural census measurements for an emitted `AlbumRecord`.
pub fn observe_album_census(
    census: &mut CorpusCensus,
    rec: &AlbumRecord,
    tr_trunc: bool,
    urls_trunc: bool,
) {
    observe_str(census, &rec.k);
    observe_str(census, &rec.t);
    observe_opt_str(census, rec.pt.as_deref());
    for s in &rec.st {
        observe_str(census, s);
    }
    for ac in &rec.ac {
        observe_str(census, &ac.id);
        observe_str(census, &ac.n);
    }
    observe_opt_str(census, rec.mb_r.as_deref());

    if tr_trunc {
        census.truncated_track_lists = census.truncated_track_lists.saturating_add(1);
    } else {
        census.max_tracks_untruncated = census.max_tracks_untruncated.max(rec.tr.len());
    }
    for tr in &rec.tr {
        observe_str(census, &tr.t);
        observe_opt_str(census, tr.rec.as_deref());
    }

    let mut total_credit_items = 0usize;
    if let Some(ref mb_p) = rec.mb_p {
        if let Some(ref roles) = mb_p.r_roles {
            census.max_role_strings = census.max_role_strings.max(roles.len());
            for r in roles {
                observe_str(census, r);
            }
        }
        for (k, n, others) in &mb_p.p {
            observe_str(census, k);
            observe_str(census, n);
            for o in others {
                observe_str(census, o);
            }
        }
        for a in &mb_p.a {
            observe_str(census, a);
        }
        census.max_tracks_untruncated = census.max_tracks_untruncated.max(mb_p.l.len());
        for list in &mb_p.l {
            census.max_tracks_untruncated = census.max_tracks_untruncated.max(list.len());
            for (title, _) in list {
                observe_str(census, title);
            }
        }
        let c_entries: usize = mb_p.c.values().map(Vec::len).sum();
        let r_entries: usize = mb_p
            .r
            .iter()
            .map(|(_, row)| row.values().map(Vec::len).sum::<usize>())
            .sum();
        total_credit_items = total_credit_items
            .saturating_add(mb_p.p.len())
            .saturating_add(c_entries)
            .saturating_add(r_entries);
    }

    if let Some(ref dc_p) = rec.dc_p {
        if let Some(ref roles) = dc_p.r_roles {
            census.max_role_strings = census.max_role_strings.max(roles.len());
            for r in roles {
                observe_str(census, r);
            }
        }
        for (k, n, others) in &dc_p.p {
            observe_str(census, k);
            observe_str(census, n);
            for o in others {
                observe_str(census, o);
            }
        }
        for a in &dc_p.a {
            observe_str(census, a);
        }
        census.max_tracks_untruncated = census.max_tracks_untruncated.max(dc_p.t.len());
        for tlist in &dc_p.t {
            census.max_tracks_untruncated = census.max_tracks_untruncated.max(tlist.len());
            for title in tlist {
                observe_str(census, title);
            }
        }
        let s_entries: usize = dc_p
            .s
            .iter()
            .map(|sheet| sheet.values().map(Vec::len).sum::<usize>())
            .sum();
        total_credit_items = total_credit_items
            .saturating_add(dc_p.p.len())
            .saturating_add(s_entries);
    }

    census.max_credits_untruncated = census.max_credits_untruncated.max(total_credit_items);

    if let Some(ref dl) = rec.dl {
        observe_str(census, &dl.tier);
        observe_str(census, &dl.dc_id);
    }

    for g in &rec.g {
        observe_str(census, g);
    }
    for s in &rec.s {
        observe_str(census, s);
    }
    for co in &rec.st_co {
        observe_str(census, &co.k);
        observe_str(census, &co.n);
    }

    if urls_trunc {
        census.truncated_url_lists = census.truncated_url_lists.saturating_add(1);
    } else {
        census.max_urls_untruncated = census.max_urls_untruncated.max(rec.urls.len());
    }
    for u in &rec.urls {
        observe_str(census, &u.k);
        observe_url(census, &u.u);
    }

    if let Some(ref x) = rec.mb_x {
        for p in &x.places {
            observe_str(census, &p.k);
            observe_str(census, &p.n);
            observe_opt_str(census, p.area.as_deref());
        }
        for s in &x.series {
            observe_str(census, &s.id);
            observe_str(census, &s.n);
        }
        for iswc in &x.iswc {
            observe_str(census, iswc);
        }
        for l in &x.lineage {
            observe_str(census, &l.k);
            observe_str(census, &l.rec);
        }
    }
}

/// Record exact structural census measurements for an emitted `PersonRecord`.
///
/// Tracks `person.dg` (discography) separately in `max_discography_untruncated` /
/// `truncated_discography_lists` instead of conflating it with credit lists
/// (`mc`, `dc`), while still observing all strings in `dg` and `nv`.
#[allow(clippy::too_many_arguments)]
pub fn observe_person_census(
    census: &mut CorpusCensus,
    rec: &PersonRecord,
    dg_trunc: bool,
    mc_trunc: bool,
    dc_trunc: bool,
    nv_trunc: bool,
    urls_trunc: bool,
    max_discography_untruncated: &mut usize,
    truncated_discography_lists: &mut u64,
) {
    observe_str(census, &rec.n);
    observe_opt_str(census, rec.sn.as_deref());
    observe_opt_str(census, rec.ty.as_deref());
    observe_opt_str(census, rec.ar.as_deref());
    observe_opt_str(census, rec.enwiki.as_deref());
    if nv_trunc {
        census.truncated_name_variations = census.truncated_name_variations.saturating_add(1);
    } else {
        census.max_name_variations_untruncated =
            census.max_name_variations_untruncated.max(rec.nv.len());
    }
    for nv in &rec.nv {
        observe_str(census, nv);
    }
    if let Some(ref ls) = rec.ls {
        observe_opt_str(census, ls.b.as_deref());
        observe_opt_str(census, ls.e.as_deref());
    }
    for s in &rec.isni {
        observe_str(census, s);
    }
    for s in &rec.ipi {
        observe_str(census, s);
    }
    if urls_trunc {
        census.truncated_url_lists = census.truncated_url_lists.saturating_add(1);
    } else {
        census.max_urls_untruncated = census.max_urls_untruncated.max(rec.urls.len());
    }
    for u in &rec.urls {
        observe_str(census, &u.k);
        observe_url(census, &u.u);
    }

    if dg_trunc {
        *truncated_discography_lists = truncated_discography_lists.saturating_add(1);
    } else {
        *max_discography_untruncated = (*max_discography_untruncated).max(rec.dg.len());
    }
    if mc_trunc {
        census.truncated_credit_lists = census.truncated_credit_lists.saturating_add(1);
    } else {
        census.max_credits_untruncated = census.max_credits_untruncated.max(rec.mc.len());
    }
    if dc_trunc {
        census.truncated_credit_lists = census.truncated_credit_lists.saturating_add(1);
    } else {
        census.max_credits_untruncated = census.max_credits_untruncated.max(rec.dc.len());
    }

    for v in rec
        .dg
        .iter()
        .chain(rec.mc.iter())
        .chain(rec.dc.iter())
        .chain(rec.rel_mb.iter())
        .chain(rec.p18.iter())
    {
        observe_json_value_strings(census, v);
    }
}

pub fn observe_title_census(census: &mut CorpusCensus, rec: &TitleRecord) {
    if rec.truncated {
        census.truncated_title_keys = census.truncated_title_keys.saturating_add(1);
    } else {
        census.max_title_candidates_untruncated =
            census.max_title_candidates_untruncated.max(rec.c.len());
    }
    for c in &rec.c {
        observe_str(census, &c.id);
    }
}

pub fn observe_barcode_census(census: &mut CorpusCensus, rec: &BarcodeRecord) {
    for c in &rec.c {
        observe_str(census, &c.id);
        observe_opt_str(census, c.th.as_deref());
    }
}

pub fn observe_discid_census(census: &mut CorpusCensus, rec: &DiscIdRecord) {
    for c in &rec.c {
        observe_str(census, &c.rg);
        observe_str(census, &c.r);
    }
}

pub fn observe_cdstub_census(census: &mut CorpusCensus, rec: &CdStubRecord) {
    observe_str(census, &rec.a);
    observe_str(census, &rec.t);
    observe_opt_str(census, rec.bc.as_deref());
}

pub fn observe_redirect_census(census: &mut CorpusCensus, rec: &RedirectRecord) {
    observe_opt_str(census, rec.rg.as_deref());
    observe_opt_str(census, rec.to.as_deref());
}

pub fn observe_gid_redirect_census(census: &mut CorpusCensus, rec: &GidRedirectRecord) {
    observe_str(census, &rec.to);
}

pub fn observe_muziekweb_census(census: &mut CorpusCensus, rec: &MuziekwebRecord) {
    observe_str(census, &rec.mw_id);
    if let Some(ref u) = rec.mw_url {
        observe_url(census, u);
    }
    for g in &rec.genres {
        observe_str(census, g);
    }
    for p in &rec.performers {
        observe_str(census, &p.mw_id);
        observe_str(census, &p.n);
    }
}

pub fn observe_acousticbrainz_census(census: &mut CorpusCensus, rec: &AcousticBrainzRecord) {
    observe_opt_str(census, rec.key.as_deref());
    observe_opt_str(census, rec.scale.as_deref());
}

fn observe_json_value_strings(census: &mut CorpusCensus, val: &serde_json::Value) {
    match val {
        serde_json::Value::String(s) => observe_str(census, s),
        serde_json::Value::Array(arr) => {
            for item in arr {
                observe_json_value_strings(census, item);
            }
        }
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                observe_str(census, k);
                observe_json_value_strings(census, v);
            }
        }
        _ => {}
    }
}
