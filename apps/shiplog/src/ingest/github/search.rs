//! Adaptive GitHub search and reconciliation across probe and result pages.

use super::{
    GithubApiBucket, GithubApiCachePhase, GithubIngestor, Granularity, SearchIssueItem,
    SearchResponse,
};
use crate::cache::CacheKey;
use crate::coverage::{day_windows, month_windows, week_windows, window_len_days};
use anyhow::{Context, Result};
use reqwest::blocking::Client;
use shiplog::schema::coverage::{CoverageSlice, TimeWindow};
use std::collections::BTreeSet;
use url::Url;

/// Keep each search independent. A PR can legitimately appear in both
/// authored and reviewed results, but a moving updated_at boundary must
/// never cause two fetches of the same review history within one search.
#[derive(Default)]
pub(super) struct SearchResults {
    seen: SearchIdentities,
    pub(super) items: Vec<SearchIssueItem>,
    pub(super) slices: Vec<CoverageSlice>,
    pub(super) partial: bool,
}

/// The search API identifies issues by ID, but the ledger identifies a PR
/// by its repository and number. Conflicts in either key mean incomplete data.
#[derive(Default)]
struct SearchIdentities {
    issues: BTreeSet<u64>,
    pulls: BTreeSet<(String, u64)>,
}

impl SearchIdentities {
    fn accept(&mut self, api_root: &Url, item: &SearchIssueItem) -> bool {
        let Some(key) = item.pull_key(api_root) else {
            return false;
        };
        // Only retained rows may claim either identity.
        if self.issues.contains(&item.id) || self.pulls.contains(&key) {
            return false;
        }
        self.issues.insert(item.id);
        self.pulls.insert(key);
        true
    }
}

impl SearchIssueItem {
    /// Validate the full repository and pull URLs before allowing either an
    /// enriched cache lookup or a credentialed detail/review request.
    fn pull_key(&self, root: &Url) -> Option<(String, u64)> {
        let repo = Url::parse(&self.repository_url).ok()?;
        let pull = Url::parse(&self.pull_request.as_ref()?.url).ok()?;
        let prefix = root.path().trim_end_matches('/');
        if self.id == 0
            || self.number == 0
            || [&repo, &pull].iter().any(|url| {
                url.origin() != root.origin()
                    || !url.username().is_empty()
                    || url.password().is_some()
                    || url.query().is_some()
                    || url.fragment().is_some()
            })
        {
            return None;
        }
        let repository = repo.path().strip_prefix(prefix)?.strip_prefix("/repos/")?;
        let (owner, name) = repository.split_once('/')?;
        if owner.is_empty() || name.is_empty() || name.contains('/') || repository.contains('%') {
            return None;
        }
        let expected = format!("/repos/{repository}/pulls/{}", self.number);
        pull.path()
            .strip_prefix(prefix)?
            .eq_ignore_ascii_case(&expected)
            .then(|| (repository.to_ascii_lowercase(), self.number))
    }
}

impl GithubIngestor {
    /// Keep each probe and fetch receipt while accumulating unique hits.
    #[mutants::skip]
    pub(super) fn collect_search_items<F>(
        &self,
        client: &Client,
        make_query: F,
        label: &str,
    ) -> Result<SearchResults>
    where
        F: Fn(&TimeWindow) -> String,
    {
        let mut results = SearchResults::default();
        for window in month_windows(self.since, self.until) {
            self.collect_window(
                client,
                &make_query,
                &window,
                Granularity::Month,
                label,
                &mut results,
            )?;
        }
        Ok(results)
    }

    #[mutants::skip]
    fn collect_window<F>(
        &self,
        client: &Client,
        make_query: &F,
        window: &TimeWindow,
        gran: Granularity,
        label: &str,
        results: &mut SearchResults,
    ) -> Result<()>
    where
        F: Fn(&TimeWindow) -> String,
    {
        let query = make_query(window);
        let meta = self.search_meta(client, &query)?;
        let meta_total = meta.total_count;
        let contradictory = meta.items.len() as u64 > meta_total || meta.items.len() > 1;
        let meta_incomplete = meta.incomplete_results || contradictory;
        let observed = meta.items.first().map(|item| item.id);
        let probe = results.slices.len();
        results.slices.push(CoverageSlice {
            window: window.clone(),
            query: query.clone(),
            total_count: meta_total,
            fetched: 0,
            incomplete_results: Some(meta_incomplete),
            notes: vec![format!("probe:{label}")],
        });

        // Decide if we need to subdivide
        let need_subdivide = meta_total > 1000 || meta_incomplete;
        let can_subdivide = gran != Granularity::Day && window_len_days(window) > 1;

        if need_subdivide && can_subdivide {
            results.slices[probe].notes.push(format!(
                "subdivide:{}",
                if meta_total > 1000 {
                    "cap"
                } else {
                    "incomplete"
                }
            ));

            let before = results.items.len();

            let subs = match gran {
                Granularity::Month => week_windows(window.since, window.until),
                Granularity::Week => day_windows(window.since, window.until),
                Granularity::Day => vec![],
            };

            for sub in subs {
                self.collect_window(client, make_query, &sub, gran.next(), label, results)?;
            }
            // The parent's count can expose holes even if every child
            // independently appears complete. An incomplete probe alone
            // makes no reliable claim about the combined total.
            let children = &results.items[before..];
            let count_mismatch = !meta.incomplete_results && children.len() as u64 != meta_total;
            let missing_row = observed.is_some_and(|id| !children.iter().any(|row| row.id == id));
            if contradictory || count_mismatch || missing_row {
                results.partial = true;
                let note = if count_mismatch {
                    "partial:subdivision_count_mismatch"
                } else {
                    "partial:subdivision_probe_mismatch"
                };
                results.slices[probe].notes.push(note.into());
            }
            return Ok(());
        }

        // Day-level overflow: can't subdivide further. We'll still fetch up to the API cap.
        let mut partial = false;
        if meta_total > 1000 || meta_incomplete {
            partial = true;
            results.slices[probe]
                .notes
                .push("partial:unresolvable_at_this_granularity".to_string());
        }

        // A complete zero-result probe already represents the entire window.
        // Keep the coverage slice pair without spending another search request.
        // An incomplete probe can still conceal results, even on a single day.
        let empty = meta_total == 0 && !meta_incomplete;
        let page = if empty {
            SearchResponse {
                total_count: 0,
                incomplete_results: false,
                items: Vec::new(),
            }
        } else {
            self.fetch_all_search_items(client, &query, meta_total, &mut results.seen)?
        };
        let fetched = page.items.len() as u64;
        partial |= page.incomplete_results
            || fetched != page.total_count
            || observed.is_some_and(|id| !page.items.iter().any(|row| row.id == id));

        // Record a fetch slice (separate from the probe for clarity)
        results.slices.push(CoverageSlice {
            window: window.clone(),
            query: query.clone(),
            total_count: page.total_count,
            fetched,
            incomplete_results: Some(partial),
            notes: if empty {
                vec![format!("fetch:{label}"), "empty:complete_probe".to_string()]
            } else {
                vec![format!("fetch:{label}")]
            },
        });

        results.items.extend(page.items);
        results.partial |= partial;
        Ok(())
    }

    #[mutants::skip]
    fn search_meta(&self, client: &Client, q: &str) -> Result<SearchResponse<SearchIssueItem>> {
        let url = self.api_url("/search/issues");
        let page = 1;
        let per_page = 1;
        let cache_key = CacheKey::search(q, page, per_page);
        self.get_json_cached(
            client,
            &url,
            &[
                ("q", q.to_string()),
                ("per_page", per_page.to_string()),
                ("page", page.to_string()),
            ],
            &cache_key,
            GithubApiBucket::Search,
            GithubApiCachePhase::SearchProbe,
        )
    }

    #[mutants::skip]
    fn fetch_all_search_items(
        &self,
        client: &Client,
        q: &str,
        expected: u64,
        seen: &mut SearchIdentities,
    ) -> Result<SearchResponse<SearchIssueItem>> {
        let url = self.api_url("/search/issues");
        let mut result = SearchResponse {
            total_count: expected,
            incomplete_results: false,
            items: Vec::new(),
        };
        let per_page = 100;
        let api_root = Url::parse(&self.api_base).context("parse GitHub API root")?;
        let mut received = 0_u64;
        let max_pages = 10; // 1000 cap
        for page in 1..=max_pages {
            let cache_key = CacheKey::search(q, page, per_page as u32);
            let resp: SearchResponse<SearchIssueItem> = self.get_json_cached(
                client,
                &url,
                &[
                    ("q", q.to_string()),
                    ("per_page", per_page.to_string()),
                    ("page", page.to_string()),
                ],
                &cache_key,
                GithubApiBucket::Search,
                GithubApiCachePhase::SearchPage,
            )?;
            // A query may change between its probe and subsequent pages.
            // Preserve the largest observed total and report any uncertainty.
            result.incomplete_results |= resp.incomplete_results || resp.total_count != expected;
            result.total_count = result.total_count.max(resp.total_count);
            // Page offsets advance by raw slots. Duplicate IDs reduce usable
            // coverage without creating an extra, potentially invalid page.
            let items_len = resp.items.len();
            received += items_len as u64;
            result.incomplete_results |= items_len > per_page;
            for item in resp.items.into_iter().take(per_page) {
                if seen.accept(&api_root, &item) {
                    result.items.push(item);
                } else {
                    result.incomplete_results = true;
                }
            }
            if received >= resp.total_count.min(1000) || items_len < per_page {
                break;
            }
        }
        Ok(result)
    }
}
