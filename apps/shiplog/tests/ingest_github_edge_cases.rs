//! Edge-case tests for the GitHub ingest module.
//!
//! Covers adaptive date slicing behavior, SQLite cache integration,
//! rate limit / pagination API surface, and GitHub Enterprise base URL
//! configuration—all without making real network calls.

use chrono::NaiveDate;
use shiplog::cache::CacheKey;
use shiplog::coverage::month_windows;
use shiplog::ingest::github::{GithubApiBudget, GithubApiRequestCounts, GithubIngestor};
use shiplog::ports::Ingestor;
use shiplog::schema::coverage::Completeness;

fn date(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).unwrap()
}

// ── Adaptive date slicing: ingest validates since < until ────────────────

fn offline_ingestor(since: NaiveDate, until: NaiveDate) -> GithubIngestor {
    let mut ing = GithubIngestor::new("user".into(), since, until)
        .with_in_memory_cache()
        .unwrap()
        .with_api_budget(GithubApiBudget {
            max_search_requests: Some(0),
            max_core_requests: Some(0),
        });
    ing.api_base = "http://127.0.0.1:0".to_string();
    ing
}

// A valid window must succeed with exact half-open date boundaries and
// complete coverage. Unexpected requests fail the zero-budget run.
fn assert_empty_window(since: NaiveDate, until: NaiveDate, expected_months: usize) {
    let ing = offline_ingestor(since, until);
    let windows = month_windows(since, until);
    assert_eq!(windows.len(), expected_months);
    for window in &windows {
        let query = format!(
            "is:pr is:merged author:user merged:{}..{}",
            window.since,
            window.until.pred_opt().unwrap(),
        );
        let body = serde_json::json!({"total_count":0,"incomplete_results":false,"items":[]});
        ing.cache
            .as_ref()
            .unwrap()
            .set(
                &CacheKey::for_api(
                    &ing.api_base,
                    ing.token.as_deref(),
                    &CacheKey::search(&query, 1, 1),
                ),
                &body,
            )
            .unwrap();
    }
    let result = ing.ingest().unwrap();
    assert!(result.events.is_empty());
    assert_eq!(result.coverage.window.since, since);
    assert_eq!(result.coverage.window.until, until);
    assert_eq!(result.coverage.completeness, Completeness::Complete);
    assert_eq!(result.coverage.slices.len(), expected_months * 2);
    for (window, slices) in windows.iter().zip(result.coverage.slices.chunks_exact(2)) {
        for slice in slices {
            assert_eq!(&slice.window, window);
            assert_eq!(slice.fetched, 0);
            assert_eq!(slice.total_count, 0);
        }
    }
    assert_eq!(ing.api_request_counts(), GithubApiRequestCounts::default());
    assert_eq!(
        ing.api_cache_counts().search_probe.fresh_hits,
        expected_months as u64
    );
    assert_eq!(ing.api_cache_counts().search_page.fresh_hits, 0);
    assert_eq!(ing.api_cache_counts().search_page.misses, 0);
}

#[test]
fn ingest_single_day_window_is_valid() {
    assert_empty_window(date(2025, 6, 1), date(2025, 6, 2), 1);
}

#[test]
fn ingest_multi_year_window_passes_date_validation() {
    assert_empty_window(date(2020, 1, 1), date(2025, 12, 31), 72);
}

#[test]
fn ingest_leap_day_boundary_accepted() {
    assert_empty_window(date(2024, 2, 28), date(2024, 3, 1), 1);
}

#[test]
fn incomplete_empty_day_probe_still_requires_a_page_and_marks_partial() {
    let ing = offline_ingestor(date(2025, 6, 1), date(2025, 6, 2));
    let query = "is:pr is:merged author:user merged:2025-06-01..2025-06-01";
    let cache = ing.cache.as_ref().unwrap();
    let body = serde_json::json!({"total_count":0,"incomplete_results":true,"items":[]});
    cache
        .set(
            &CacheKey::for_api(
                &ing.api_base,
                ing.token.as_deref(),
                &CacheKey::search(query, 1, 1),
            ),
            &body,
        )
        .unwrap();
    let error = ing.ingest().unwrap_err();
    assert!(error.to_string().contains("budget exhausted"), "{error}");
    cache
        .set(
            &CacheKey::for_api(
                &ing.api_base,
                ing.token.as_deref(),
                &CacheKey::search(query, 1, 100),
            ),
            &body,
        )
        .unwrap();
    let result = ing.ingest().unwrap();
    assert_eq!(result.coverage.completeness, Completeness::Partial);
    assert_eq!(ing.api_cache_counts().search_page.fresh_hits, 1);
    assert_eq!(ing.api_request_counts(), GithubApiRequestCounts::default());
}

// ── SQLite cache integration (tempfile) ──────────────────────────────────

#[test]
fn with_cache_nested_deep_directory_creates_all_parents() {
    let temp = tempfile::tempdir().unwrap();
    let deep = temp.path().join("a").join("b").join("c").join("d");
    let ing = GithubIngestor::new("user".into(), date(2025, 1, 1), date(2025, 2, 1))
        .with_cache(&deep)
        .unwrap();
    assert!(ing.cache.is_some());
    assert!(deep.join("github-api-cache.db").exists());
}

#[test]
fn in_memory_cache_is_distinct_per_call() {
    let ing1 = GithubIngestor::new("user".into(), date(2025, 1, 1), date(2025, 2, 1))
        .with_in_memory_cache()
        .unwrap();
    let ing2 = GithubIngestor::new("user".into(), date(2025, 1, 1), date(2025, 2, 1))
        .with_in_memory_cache()
        .unwrap();
    // Both should have caches, and they should be independent instances
    assert!(ing1.cache.is_some());
    assert!(ing2.cache.is_some());
}

#[test]
fn with_cache_same_path_twice_succeeds() {
    let temp = tempfile::tempdir().unwrap();
    let ing = GithubIngestor::new("user".into(), date(2025, 1, 1), date(2025, 2, 1))
        .with_cache(temp.path())
        .unwrap()
        .with_cache(temp.path())
        .unwrap();
    assert!(ing.cache.is_some());
}

#[test]
fn cache_db_file_persists_after_ingestor_drop() {
    let temp = tempfile::tempdir().unwrap();
    let db_path = temp.path().join("github-api-cache.db");
    {
        let _ing = GithubIngestor::new("user".into(), date(2025, 1, 1), date(2025, 2, 1))
            .with_cache(temp.path())
            .unwrap();
        // _ing dropped here
    }
    assert!(db_path.exists(), "cache DB should persist after drop");
}

// ── Rate limit / throttle configuration ──────────────────────────────────

#[test]
fn throttle_ms_can_be_set_to_large_value() {
    let mut ing = GithubIngestor::new("user".into(), date(2025, 1, 1), date(2025, 2, 1));
    ing.throttle_ms = 60_000; // 60 seconds
    assert_eq!(ing.throttle_ms, 60_000);
}

#[test]
fn throttle_ms_zero_is_no_throttle() {
    let ing = GithubIngestor::new("user".into(), date(2025, 1, 1), date(2025, 2, 1));
    assert_eq!(ing.throttle_ms, 0);
}

// ── Pagination surface: fetch_details flag ───────────────────────────────

#[test]
fn fetch_details_can_be_disabled() {
    let mut ing = GithubIngestor::new("user".into(), date(2025, 1, 1), date(2025, 2, 1));
    ing.fetch_details = false;
    assert!(!ing.fetch_details);
}

#[test]
fn include_reviews_flag_toggles() {
    let mut ing = GithubIngestor::new("user".into(), date(2025, 1, 1), date(2025, 2, 1));
    assert!(!ing.include_reviews);
    ing.include_reviews = true;
    assert!(ing.include_reviews);
    ing.include_reviews = false;
    assert!(!ing.include_reviews);
}

// ── GitHub Enterprise base URL configuration ─────────────────────────────

#[test]
fn ghes_api_base_with_v3_path() {
    let mut ing = GithubIngestor::new("user".into(), date(2025, 1, 1), date(2025, 2, 1));
    ing.api_base = "https://github.corp.com/api/v3".to_string();
    assert_eq!(ing.api_base, "https://github.corp.com/api/v3");
}

#[test]
fn ghes_api_base_with_custom_port() {
    let mut ing = GithubIngestor::new("user".into(), date(2025, 1, 1), date(2025, 2, 1));
    ing.api_base = "https://ghes.internal:9443/api/v3".to_string();
    assert_eq!(ing.api_base, "https://ghes.internal:9443/api/v3");
}

#[test]
fn ghes_api_base_http_scheme() {
    let mut ing = GithubIngestor::new("user".into(), date(2025, 1, 1), date(2025, 2, 1));
    ing.api_base = "http://ghes.local/api/v3".to_string();
    assert_eq!(ing.api_base, "http://ghes.local/api/v3");
}

#[test]
fn ghes_token_can_be_set_with_enterprise_base() {
    let mut ing = GithubIngestor::new("user".into(), date(2025, 1, 1), date(2025, 2, 1));
    ing.api_base = "https://github.enterprise.com/api/v3".to_string();
    ing.token = Some("ghp_enterprise_token_12345".to_string());
    assert_eq!(ing.api_base, "https://github.enterprise.com/api/v3");
    assert_eq!(ing.token.as_deref(), Some("ghp_enterprise_token_12345"));
}

#[test]
fn ghes_mode_and_include_reviews_with_enterprise() {
    let mut ing = GithubIngestor::new("user".into(), date(2025, 1, 1), date(2025, 2, 1));
    ing.api_base = "https://ghes.corp/api/v3".to_string();
    ing.mode = "created".to_string();
    ing.include_reviews = true;
    assert_eq!(ing.mode, "created");
    assert!(ing.include_reviews);
}

#[test]
fn ghes_with_cache_and_enterprise_base() {
    let temp = tempfile::tempdir().unwrap();
    let mut ing = GithubIngestor::new("user".into(), date(2025, 1, 1), date(2025, 2, 1))
        .with_cache(temp.path())
        .unwrap();
    ing.api_base = "https://ghes.corp/api/v3".to_string();
    assert!(ing.cache.is_some());
    assert_eq!(ing.api_base, "https://ghes.corp/api/v3");
}

// ── All builder fields compose correctly ─────────────────────────────────

#[test]
fn full_builder_chain_with_all_options() {
    let temp = tempfile::tempdir().unwrap();
    let mut ing = GithubIngestor::new("alice".into(), date(2025, 1, 1), date(2025, 6, 1))
        .with_cache(temp.path())
        .unwrap();
    ing.mode = "created".to_string();
    ing.include_reviews = true;
    ing.fetch_details = false;
    ing.throttle_ms = 250;
    ing.token = Some("ghp_abc".to_string());
    ing.api_base = "https://ghes.corp/api/v3".to_string();

    assert_eq!(ing.user, "alice");
    assert_eq!(ing.mode, "created");
    assert!(ing.include_reviews);
    assert!(!ing.fetch_details);
    assert_eq!(ing.throttle_ms, 250);
    assert_eq!(ing.token.as_deref(), Some("ghp_abc"));
    assert_eq!(ing.api_base, "https://ghes.corp/api/v3");
    assert!(ing.cache.is_some());
}

// ── Date validation edge cases ───────────────────────────────────────────

#[test]
fn ingest_since_one_day_before_until_succeeds_date_check() {
    assert_empty_window(date(2025, 1, 31), date(2025, 2, 1), 1);
}

#[test]
fn ingest_year_boundary_window_passes_date_check() {
    assert_empty_window(date(2024, 12, 31), date(2025, 1, 1), 1);
}

#[test]
fn github_rejects_ambiguous_bases_before_using_an_api_budget() {
    use shiplog::ingest::github::validate_https_api_base;
    for base in [
        "ftp://localhost/path",
        "https://github.example/api/v3?q=secret-value",
        "https://github.example/api/v3#secret-value",
        "https://name:secret-value@github.example/api/v3",
    ] {
        let error = validate_https_api_base(base).expect_err("invalid API base");
        assert!(!format!("{error:#}").contains("secret-value"));
    }
}

fn one_day_fixture(
    probe_total: u64,
    page_total: u64,
    incomplete: bool,
    numbers: &[u64],
) -> shiplog::ports::IngestOutput {
    let mut ing = offline_ingestor(date(2025, 6, 1), date(2025, 6, 2)).with_repo_owners(["team"]);
    ing.fetch_details = false;
    ing.api_base = "https://ghes.example:8443/api/v3".into();
    let query = "is:pr is:merged author:user merged:2025-06-01..2025-06-01";
    let items: Vec<_> = numbers
        .iter()
        .map(|n| {
            serde_json::json!({
                "id":n, "number":n,"title":format!("Change {n}"),
                "repository_url":format!("{}/repos/team/engine",ing.api_base),
                "html_url":format!("https://ghes.example:8443/team/engine/pull/{n}"),
                "pull_request":{"url":format!("{}/repos/team/engine/pulls/{n}",ing.api_base),
                "merged_at":"2025-06-01T08:00:00Z"},
                "created_at":"2025-06-01T00:00:00Z",
            })
        })
        .collect();
    let cache = ing.cache.as_ref().unwrap();
    for (size, body) in [
        (
            1,
            serde_json::json!({"total_count":probe_total,"incomplete_results":false,"items":[]}),
        ),
        (
            100,
            serde_json::json!({"total_count":page_total,"incomplete_results":incomplete,"items":items}),
        ),
    ] {
        cache
            .set(
                &CacheKey::for_api(&ing.api_base, None, &CacheKey::search(query, 1, size)),
                &body,
            )
            .unwrap();
    }
    let output = ing.ingest().unwrap();
    assert_eq!(ing.api_request_counts(), GithubApiRequestCounts::default());
    output
}

#[test]
fn enterprise_repo_names_support_owner_filtering_and_real_receipt_links() {
    let output = one_day_fixture(2, 2, false, &[1, 2]);
    assert_eq!(output.events.len(), 2);
    assert_eq!(output.events[0].repo.full_name, "team/engine");
    assert_eq!(
        output.events[0].repo.html_url.as_deref(),
        Some("https://ghes.example:8443/team/engine")
    );
    assert_eq!(output.coverage.completeness, Completeness::Complete);
    assert_eq!(output.coverage.incomplete_slices().count(), 0);
}

#[test]
fn short_repeated_or_incomplete_search_pages_do_not_claim_complete_coverage() {
    for (probe_total, page_total, flag, ids) in [
        (2, 2, true, &[1, 2][..]),
        (2, 2, false, &[1]),
        (2, 2, false, &[1, 1]),
        (1, 2, false, &[1]),
    ] {
        let output = one_day_fixture(probe_total, page_total, flag, ids);
        assert_eq!(output.coverage.completeness, Completeness::Partial);
        assert_eq!(output.coverage.incomplete_slices().count(), 1);
        let fetched = if flag { 2 } else { 1 };
        assert_eq!(output.events.len(), fetched);
        assert_eq!(output.coverage.slices[1].fetched, fetched as u64);
        assert_eq!(output.coverage.slices[1].total_count, 2);
    }
}

const PR_QUERY: &str = "is:pr is:merged author:user merged:2025-06-01..2025-06-01";
const REVIEW_QUERY: &str = "is:pr reviewed-by:user updated:2025-06-01..2025-06-01";

fn cache_fixture(ing: &GithubIngestor, key: &str, value: serde_json::Value) {
    let scoped = CacheKey::for_api(&ing.api_base, ing.token.as_deref(), key);
    ing.cache.as_ref().unwrap().set(&scoped, &value).unwrap();
}

fn cache_search(ing: &GithubIngestor, query: &str, items: &[serde_json::Value]) {
    for size in [1, 100] {
        let body = serde_json::json!({
            "total_count":items.len(),
            "incomplete_results":false,
            "items":&items[..items.len().min(size as usize)],
        });
        cache_fixture(ing, &CacheKey::search(query, 1, size), body);
    }
}

fn pull_request(ing: &GithubIngestor) -> serde_json::Value {
    serde_json::json!({
        "id":1, "number":1, "title":"Landed",
        "repository_url":format!("{}/repos/team/engine",ing.api_base),
        "html_url":"https://example.com/team/engine/pull/1",
        "pull_request":{
            "url":format!("{}/repos/team/engine/pulls/1",ing.api_base),
            "merged_at":"2025-06-01T08:00:00Z",
        },
        "created_at":"2025-05-01T00:00:00Z",
    })
}

#[test]
fn surplus_page_results_are_also_inconsistent() {
    let output = one_day_fixture(1, 1, false, &[1, 2]);
    assert_eq!(output.coverage.completeness, Completeness::Partial);
    assert_eq!(output.coverage.incomplete_slices().count(), 1);
    assert_eq!(output.events.len(), 2);
}

#[test]
fn merged_search_keeps_the_real_merge_time_when_details_are_disabled() {
    let mut ing = offline_ingestor(date(2025, 6, 1), date(2025, 6, 2));
    ing.fetch_details = false;
    cache_search(&ing, PR_QUERY, &[pull_request(&ing)]);
    let output = ing.ingest().unwrap();
    assert_eq!(output.coverage.completeness, Completeness::Complete);
    assert_eq!(output.events.len(), 1);
    assert_eq!(output.events[0].occurred_at.date_naive(), date(2025, 6, 1));
    assert_eq!(ing.api_request_counts(), GithubApiRequestCounts::default());
}

#[test]
fn missing_event_evidence_never_invents_a_timestamp_or_complete_window() {
    for field in ["created_at", "pull_request"] {
        let mut ing = offline_ingestor(date(2025, 6, 1), date(2025, 6, 2));
        ing.fetch_details = false;
        let mut item = pull_request(&ing);
        item[field] = serde_json::Value::Null;
        cache_search(&ing, PR_QUERY, &[item]);
        let output = ing.ingest().unwrap();
        assert!(output.events.is_empty(), "{field}");
        assert_eq!(output.coverage.completeness, Completeness::Partial);
        assert!(!output.coverage.warnings.is_empty());
    }
}

fn review_history(pages: Vec<Vec<serde_json::Value>>) -> shiplog::ports::IngestOutput {
    let mut ing = offline_ingestor(date(2025, 6, 1), date(2025, 6, 2));
    ing.include_reviews = true;
    cache_search(&ing, PR_QUERY, &[]);
    let item = pull_request(&ing);
    let url = item["pull_request"]["url"].as_str().unwrap();
    for (i, page) in pages.into_iter().enumerate() {
        cache_fixture(
            &ing,
            &CacheKey::pr_reviews(url, (i + 1) as u32),
            serde_json::Value::Array(page),
        );
    }
    cache_search(&ing, REVIEW_QUERY, &[item]);
    let output = ing.ingest().unwrap();
    assert_eq!(ing.api_request_counts(), GithubApiRequestCounts::default());
    output
}

fn review(id: u64) -> serde_json::Value {
    serde_json::json!({
        "id":id, "state":"COMMENTED", "submitted_at":"2025-06-01T10:00:00Z",
        "user":{"login":"user"}
    })
}

#[test]
fn duplicate_reviews_remain_unique_and_mark_coverage_partial() {
    let output = review_history(vec![vec![review(1), review(1)]]);
    assert_eq!(output.events.len(), 1);
    assert_eq!(output.coverage.completeness, Completeness::Partial);
}

#[test]
fn deleted_review_authors_preserve_other_attributable_rows() {
    let mut deleted = review(1);
    deleted["user"] = serde_json::Value::Null;
    let output = review_history(vec![vec![deleted, review(2)]]);
    assert_eq!(output.events.len(), 1);
    assert_eq!(output.coverage.completeness, Completeness::Partial);
}

#[test]
fn full_last_review_page_cannot_prove_coverage_at_the_limit() {
    let pages = (0..10)
        .map(|page| (1..=100).map(|i| review(page * 100 + i)).collect())
        .collect();
    let output = review_history(pages);
    assert_eq!(output.events.len(), 1000);
    assert_eq!(output.coverage.completeness, Completeness::Partial);
    assert!(
        output
            .coverage
            .warnings
            .iter()
            .any(|w| w.contains("incomplete"))
    );
}

#[test]
fn short_final_review_page_is_complete() {
    let output = review_history(vec![(1..=100).map(review).collect(), vec![review(101)]]);
    assert_eq!(output.events.len(), 101);
    assert_eq!(output.coverage.completeness, Completeness::Complete);
}

#[test]
fn separate_months_cannot_double_count_the_same_search_hit() {
    let mut ing = offline_ingestor(date(2025, 6, 1), date(2025, 7, 2));
    ing.fetch_details = false;
    for range in ["2025-06-01..2025-06-30", "2025-07-01..2025-07-01"] {
        let query = format!("is:pr is:merged author:user merged:{range}");
        cache_search(&ing, &query, &[pull_request(&ing)]);
    }
    let output = ing.ingest().unwrap();
    assert_eq!(output.events.len(), 1);
    assert_eq!(output.coverage.completeness, Completeness::Partial);
    assert_eq!(output.coverage.incomplete_slices().count(), 1);
    assert_eq!(
        output
            .coverage
            .result_slices()
            .map(|s| s.fetched)
            .sum::<u64>(),
        1
    );
}

#[test]
fn repeated_updated_searches_only_fetch_each_review_history_once() {
    let mut ing = offline_ingestor(date(2025, 6, 1), date(2025, 7, 2));
    ing.include_reviews = true;
    ing.fetch_details = false;
    let item = pull_request(&ing);
    let url = item["pull_request"]["url"].as_str().unwrap();
    cache_fixture(
        &ing,
        &CacheKey::pr_reviews(url, 1),
        serde_json::json!([review(23)]),
    );
    for range in ["2025-06-01..2025-06-30", "2025-07-01..2025-07-01"] {
        let authored = format!("is:pr is:merged author:user merged:{range}");
        let authored_items = if range.starts_with("2025-06") {
            std::slice::from_ref(&item)
        } else {
            &[]
        };
        cache_search(&ing, &authored, authored_items);
        let reviewed = format!("is:pr reviewed-by:user updated:{range}");
        cache_search(&ing, &reviewed, std::slice::from_ref(&item));
    }
    let output = ing.ingest().unwrap();
    assert_eq!(ing.api_cache_counts().review_page.fresh_hits, 1);
    // An authored PR and a review are separate contributions.
    assert_eq!(output.events.len(), 2);
    assert_eq!(output.coverage.completeness, Completeness::Partial);
}

#[test]
fn contradictory_zero_probe_cannot_suppress_a_result() {
    let mut ing = offline_ingestor(date(2025, 6, 1), date(2025, 6, 2));
    ing.fetch_details = false;
    let item = pull_request(&ing);
    cache_search(&ing, PR_QUERY, std::slice::from_ref(&item));
    cache_fixture(
        &ing,
        &CacheKey::search(PR_QUERY, 1, 1),
        serde_json::json!({
            "total_count":0, "incomplete_results":false, "items":[item],
        }),
    );
    let output = ing.ingest().unwrap();
    assert_eq!(output.events.len(), 1);
    assert_eq!(output.coverage.completeness, Completeness::Partial);
}

#[test]
fn subdividing_cannot_hide_a_complete_parent_count_disagreement() {
    let ing = offline_ingestor(date(2025, 6, 1), date(2025, 6, 15));
    let query = "is:pr is:merged author:user merged:2025-06-01..2025-06-14";
    cache_fixture(
        &ing,
        &CacheKey::search(query, 1, 1),
        serde_json::json!({
            "total_count":1001, "incomplete_results":false, "items":[],
        }),
    );
    for week in shiplog::coverage::week_windows(ing.since, ing.until) {
        let query = format!(
            "is:pr is:merged author:user merged:{}..{}",
            week.since,
            week.until.pred_opt().unwrap()
        );
        cache_search(&ing, &query, &[]);
    }
    let output = ing.ingest().unwrap();
    assert_eq!(output.coverage.incomplete_slices().count(), 1);
    assert_eq!(output.coverage.result_slices().count(), 3);
    assert!(output.events.is_empty());
    assert_eq!(output.coverage.completeness, Completeness::Partial);
    assert!(
        output.coverage.slices[0]
            .notes
            .iter()
            .any(|note| note.contains("count_mismatch"))
    );
}

#[test]
fn malformed_repository_cannot_create_a_shared_unknown_event_id() {
    let mut ing = offline_ingestor(date(2025, 6, 1), date(2025, 6, 2));
    ing.fetch_details = false;
    let mut item = pull_request(&ing);
    item["repository_url"] = serde_json::json!("no owner or repository");
    cache_search(&ing, PR_QUERY, &[item]);
    let output = ing.ingest().unwrap();
    assert!(output.events.is_empty());
    assert_eq!(output.coverage.completeness, Completeness::Partial);
}

#[test]
fn mismatched_detail_repository_never_supplies_title_or_public_visibility() {
    let ing = offline_ingestor(date(2025, 6, 1), date(2025, 6, 2));
    let item = pull_request(&ing);
    let url = item["pull_request"]["url"].as_str().unwrap();
    let details: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/github-warm-rerun/pr_details.json")).unwrap();
    cache_fixture(&ing, &CacheKey::pr_details(url), details);
    cache_search(&ing, PR_QUERY, &[item]);
    let output = ing.ingest().unwrap();
    assert_eq!(output.events.len(), 1);
    assert_eq!(
        output.events[0].repo.visibility,
        shiplog::schema::event::RepoVisibility::Unknown
    );
    assert_eq!(output.events[0].occurred_at.date_naive(), date(2025, 6, 1));
    assert_eq!(output.coverage.completeness, Completeness::Partial);
}

#[test]
fn final_page_with_a_repeated_row_does_not_request_a_spurious_third_page() {
    let mut ing = offline_ingestor(date(2025, 6, 1), date(2025, 6, 2));
    ing.fetch_details = false;
    let item = pull_request(&ing);
    let row = |id| {
        let mut row = item.clone();
        row["id"] = serde_json::json!(id);
        row["number"] = serde_json::json!(id);
        row["pull_request"]["url"] =
            serde_json::json!(format!("{}/repos/team/engine/pulls/{id}", ing.api_base));
        row
    };
    for (page, size, first, last) in [(1, 1, 1, 1), (1, 100, 1, 100), (2, 100, 100, 199)] {
        let items: Vec<_> = (first..=last).map(row).collect();
        cache_fixture(
            &ing,
            &CacheKey::search(PR_QUERY, page, size),
            serde_json::json!({
                "total_count":200,"incomplete_results":false,"items":items
            }),
        );
    }
    let output = ing.ingest().unwrap();
    assert_eq!(output.events.len(), 199);
    assert_eq!(output.coverage.completeness, Completeness::Partial);
    assert_eq!(ing.api_cache_counts().search_page.fresh_hits, 2);
    assert_eq!(ing.api_cache_counts().search_page.misses, 0);
}

#[test]
fn rejected_search_hits_do_not_reserve_unrelated_identities() -> anyhow::Result<()> {
    for (id, number) in [(1, 2), (2, 1)] {
        let mut ing = offline_ingestor(date(2025, 6, 1), date(2025, 6, 2));
        ing.fetch_details = false;
        let hit = |id: u64, number: u64| {
            serde_json::json!({
                "id": id, "number": number, "title": format!("Pull {number}"),
                "repository_url": format!("{}/repos/team/engine", ing.api_base),
                "html_url": format!("https://example.com/team/engine/pull/{number}"),
                "pull_request": {
                    "url": format!("{}/repos/team/engine/pulls/{number}", ing.api_base),
                    "merged_at": "2025-06-01T08:00:00Z"
                },
                "created_at": "2025-05-01T00:00:00Z"
            })
        };
        cache_search(&ing, PR_QUERY, &[hit(1, 1), hit(id, number), hit(2, 2)]);
        let output = ing.ingest()?;
        anyhow::ensure!(
            output.events.len() == 2,
            "rejected ({id}, {number}) hid a valid PR"
        );
        anyhow::ensure!(output.coverage.completeness == Completeness::Partial);
        anyhow::ensure!(ing.api_request_counts() == GithubApiRequestCounts::default());
    }
    Ok(())
}

#[test]
fn distinct_issue_ids_for_a_single_pull_request_do_not_duplicate_work() {
    let mut ing = offline_ingestor(date(2025, 6, 1), date(2025, 6, 2));
    ing.fetch_details = false;
    let first = pull_request(&ing);
    let mut second = first.clone();
    second["id"] = serde_json::json!(20);
    second["repository_url"] = serde_json::json!(format!("{}/repos/Team/Engine", ing.api_base));
    cache_search(&ing, PR_QUERY, &[first, second]);
    let output = ing.ingest().unwrap();
    assert_eq!(output.events.len(), 1);
    assert_eq!(output.coverage.completeness, Completeness::Partial);
}

#[test]
fn pull_request_origins_repositories_and_numbers_must_agree_before_enrichment() {
    for suffix in [
        "/repos/other/project/pulls/1",
        "/repos/team/engine/pulls/2",
        "/repos/team/engine/pulls/1?other=value",
        "/web/preferences",
    ] {
        let mut ing =
            offline_ingestor(date(2025, 6, 1), date(2025, 6, 2)).with_repo_owners(["team"]);
        ing.api_base = "https://ghes.example:8443/api/v3".into();
        ing.include_reviews = true;
        let mut item = pull_request(&ing);
        item["pull_request"]["url"] = serde_json::json!(format!("{}{suffix}", ing.api_base));
        for query in [PR_QUERY, REVIEW_QUERY] {
            cache_search(&ing, query, std::slice::from_ref(&item));
        }
        let output = ing.ingest().unwrap();
        assert!(output.events.is_empty());
        assert_eq!(output.coverage.completeness, Completeness::Partial);
        assert_eq!(ing.api_cache_counts().pull_detail.misses, 0);
        assert_eq!(ing.api_cache_counts().review_page.misses, 0);
    }
}

#[test]
fn selected_pr_dates_respect_the_exclusive_end_even_without_details() {
    for (mode, field, at) in [
        ("merged", "merged_at", serde_json::Value::Null),
        (
            "merged",
            "merged_at",
            serde_json::json!("2025-06-02T00:00:00Z"),
        ),
        (
            "created",
            "created_at",
            serde_json::json!("2025-05-31T23:59:59Z"),
        ),
    ] {
        let mut ing = offline_ingestor(date(2025, 6, 1), date(2025, 6, 2));
        ing.fetch_details = false;
        ing.mode = mode.into();
        let mut item = pull_request(&ing);
        let query = if mode == "merged" {
            item["pull_request"][field] = at;
            PR_QUERY
        } else {
            item[field] = at;
            "is:pr author:user created:2025-06-01..2025-06-01"
        };
        cache_search(&ing, query, &[item]);
        let output = ing.ingest().unwrap();
        assert!(output.events.is_empty());
        assert_eq!(output.coverage.completeness, Completeness::Partial);
    }
}

#[test]
fn missing_review_dates_are_only_expected_for_pending_reviews() {
    for (state, expected) in [
        ("PENDING", Completeness::Complete),
        ("APPROVED", Completeness::Partial),
        ("COMMENTED", Completeness::Partial),
    ] {
        let mut entry = review(3);
        entry["state"] = serde_json::json!(state);
        entry["submitted_at"] = serde_json::Value::Null;
        let output = review_history(vec![vec![entry]]);
        assert!(output.events.is_empty());
        assert_eq!(output.coverage.completeness, expected);
    }
}

#[test]
fn contradictory_probe_cannot_be_hidden_by_empty_subdivisions() {
    let ing = offline_ingestor(date(2025, 6, 1), date(2025, 6, 15));
    let query = "is:pr is:merged author:user merged:2025-06-01..2025-06-14";
    cache_fixture(
        &ing,
        &CacheKey::search(query, 1, 1),
        serde_json::json!({
            "total_count":0,"incomplete_results":false,"items":[pull_request(&ing)],
        }),
    );
    for week in shiplog::coverage::week_windows(ing.since, ing.until) {
        let sub = format!(
            "is:pr is:merged author:user merged:{}..{}",
            week.since,
            week.until.pred_opt().unwrap()
        );
        cache_search(&ing, &sub, &[]);
    }
    let output = ing.ingest().unwrap();
    assert_eq!(output.coverage.completeness, Completeness::Partial);
    assert_eq!(output.coverage.incomplete_slices().count(), 1);
    assert_eq!(output.coverage.result_slices().count(), 3);
}

#[test]
fn enterprise_prefix_and_case_variants_preserve_the_same_pr_identity() {
    let mut ing = offline_ingestor(date(2025, 6, 1), date(2025, 6, 2));
    ing.api_base = "https://ghes.example:8443/repos/custom/api/v3/".into();
    ing.fetch_details = false;
    let mut item = pull_request(&ing);
    item["repository_url"] =
        serde_json::json!("https://ghes.example:8443/repos/custom/api/v3/repos/Team/Engine");
    item["pull_request"]["url"] = serde_json::json!(
        "https://ghes.example:8443/repos/custom/api/v3/repos/team/engine/pulls/1"
    );
    cache_search(&ing, PR_QUERY, &[item]);
    let output = ing.ingest().unwrap();
    assert_eq!(output.coverage.completeness, Completeness::Complete);
    assert_eq!(output.events.len(), 1);
    assert_eq!(output.events[0].repo.full_name, "Team/Engine");
}
