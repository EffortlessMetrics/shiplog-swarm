use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

/// A half-open date range `[since, until)` used for query windows.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TimeWindow {
    /// Inclusive start date (YYYY-MM-DD).
    pub since: NaiveDate,
    /// Exclusive end date (YYYY-MM-DD).
    pub until: NaiveDate,
}

impl TimeWindow {
    /// Returns `true` if `d` falls within the half-open range `[since, until)`.
    ///
    /// # Examples
    ///
    /// ```
    /// use shiplog::schema::coverage::TimeWindow;
    /// use chrono::NaiveDate;
    ///
    /// let w = TimeWindow {
    ///     since: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
    ///     until: NaiveDate::from_ymd_opt(2025, 2, 1).unwrap(),
    /// };
    ///
    /// assert!(w.contains(NaiveDate::from_ymd_opt(2025, 1, 15).unwrap()));
    /// assert!(w.contains(w.since));     // inclusive start
    /// assert!(!w.contains(w.until));    // exclusive end
    /// ```
    pub fn contains(&self, d: NaiveDate) -> bool {
        d >= self.since && d < self.until
    }
}

/// How complete the data fetch was for a given window.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum Completeness {
    /// All expected data was fetched.
    Complete,
    /// Some data may be missing.
    Partial,
    /// Completeness could not be determined.
    Unknown,
}

impl std::fmt::Display for Completeness {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Complete => f.write_str("Complete"),
            Self::Partial => f.write_str("Partial"),
            Self::Unknown => f.write_str("Unknown"),
        }
    }
}

/// One query window and what happened.
///
/// This is intentionally verbose.
/// Coverage is a first-class output, not a footnote.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CoverageSlice {
    /// Time window this slice covers.
    pub window: TimeWindow,
    /// The search query that produced this slice.
    pub query: String,
    /// Total results reported by the source.
    pub total_count: u64,
    /// How many results were actually fetched.
    pub fetched: u64,
    /// Whether the source flagged results as incomplete.
    pub incomplete_results: Option<bool>,
    /// Free-text notes about this slice.
    pub notes: Vec<String>,
}

/// The coverage manifest for a run.
///
/// # Examples
///
/// ```
/// use shiplog::schema::coverage::*;
/// use shiplog::ids::RunId;
/// use chrono::{NaiveDate, Utc};
///
/// let manifest = CoverageManifest {
///     run_id: RunId::now("test"),
///     generated_at: Utc::now(),
///     user: "octocat".into(),
///     window: TimeWindow {
///         since: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
///         until: NaiveDate::from_ymd_opt(2025, 4, 1).unwrap(),
///     },
///     mode: "merged".into(),
///     sources: vec!["github".into()],
///     slices: vec![],
///     warnings: vec![],
///     completeness: Completeness::Complete,
/// };
/// assert_eq!(manifest.user, "octocat");
/// assert_eq!(manifest.completeness, Completeness::Complete);
/// ```
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CoverageManifest {
    /// Unique identifier for the run that produced this manifest.
    pub run_id: shiplog::ids::RunId,
    /// When the manifest was generated.
    pub generated_at: chrono::DateTime<chrono::Utc>,
    /// GitHub username the run targeted.
    pub user: String,
    /// Overall time window for the run.
    pub window: TimeWindow,
    /// "created" or "merged".
    pub mode: String,
    /// Source systems queried (e.g. `["github"]`).
    pub sources: Vec<String>,
    /// Per-window coverage slices with fetch statistics.
    pub slices: Vec<CoverageSlice>,
    /// Human-readable warnings encountered during the run.
    pub warnings: Vec<String>,
    /// Overall completeness verdict.
    pub completeness: Completeness,
}

impl CoverageManifest {
    /// Result-bearing slices. GitHub records a metadata probe immediately
    /// before each fetch or subdivision. Keep those probes in the raw receipt
    /// without counting the same rows twice or treating them as lost events.
    pub fn result_slices(&self) -> impl Iterator<Item = &CoverageSlice> {
        self.slices
            .iter()
            .enumerate()
            .filter_map(|(i, slice)| (!self.is_paired_probe(i, slice)).then_some(slice))
    }

    fn is_paired_probe(&self, i: usize, slice: &CoverageSlice) -> bool {
        self.slices
            .get(i + 1)
            .is_some_and(|next| slice.probes(next))
    }

    /// Include unresolved discrepancies from subdivided probes without
    /// counting their rows a second time in result totals.
    pub fn incomplete_slices(&self) -> impl Iterator<Item = &CoverageSlice> {
        self.slices.iter().enumerate().filter_map(|(i, slice)| {
            let discrepancy = slice.notes.iter().any(|note| {
                matches!(
                    note.as_str(),
                    "partial:subdivision_count_mismatch" | "partial:subdivision_probe_mismatch"
                )
            });
            let short =
                slice.incomplete_results.unwrap_or(false) || slice.fetched < slice.total_count;
            (discrepancy || (short && !self.is_paired_probe(i, slice))).then_some(slice)
        })
    }
}

impl CoverageSlice {
    fn probes(&self, next: &Self) -> bool {
        if self.fetched != 0 || self.window.since != next.window.since {
            return false;
        }
        fn tag(slice: &CoverageSlice) -> Option<&str> {
            slice.notes.first().map(String::as_str)
        }
        let fetch = match tag(self) {
            Some("probe:prs") => "fetch:prs",
            Some("probe:reviews") => "fetch:reviews",
            _ => return false,
        };
        if tag(next) == Some(fetch) {
            return self.window == next.window
                && self.query == next.query
                // A fetch can discover additional results or an incomplete
                // page. Only discard the probe when the fetch preserves its
                // counts and any uncertainty.
                && next.total_count >= self.total_count
                && (next.incomplete_results == Some(true)
                    || (self.total_count == next.total_count && self.incomplete_results == next.incomplete_results));
        }
        tag(next) == tag(self)
            && next.window.until <= self.window.until
            && self
                .notes
                .iter()
                .any(|note| matches!(note.as_str(), "subdivide:cap" | "subdivide:incomplete"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window() -> TimeWindow {
        TimeWindow {
            since: NaiveDate::from_ymd_opt(2025, 1, 10).unwrap(),
            until: NaiveDate::from_ymd_opt(2025, 1, 20).unwrap(),
        }
    }

    #[test]
    fn contains_inclusive_start_boundary() {
        let w = window();
        assert!(w.contains(w.since));
    }

    #[test]
    fn contains_exclusive_end_boundary() {
        let w = window();
        assert!(!w.contains(w.until));
    }

    #[test]
    fn contains_day_before_until() {
        let w = window();
        let day_before = w.until.pred_opt().unwrap();
        assert!(w.contains(day_before));
    }

    #[test]
    fn contains_before_window() {
        let w = window();
        let before = w.since.pred_opt().unwrap();
        assert!(!w.contains(before));
    }

    #[test]
    fn contains_after_window() {
        let w = window();
        let after = w.until.succ_opt().unwrap();
        assert!(!w.contains(after));
    }

    #[test]
    fn completeness_serde_roundtrip() {
        for variant in [
            Completeness::Complete,
            Completeness::Partial,
            Completeness::Unknown,
        ] {
            let json = serde_json::to_string(&variant).unwrap();
            let back: Completeness = serde_json::from_str(&json).unwrap();
            assert_eq!(variant, back);
        }
    }

    #[test]
    fn coverage_slice_serde_roundtrip() {
        let slice = CoverageSlice {
            window: window(),
            query: "author:octocat is:merged".into(),
            total_count: 10,
            fetched: 10,
            incomplete_results: Some(false),
            notes: vec!["all fetched".into()],
        };
        let json = serde_json::to_string(&slice).unwrap();
        let back: CoverageSlice = serde_json::from_str(&json).unwrap();
        assert_eq!(slice, back);
    }

    #[test]
    fn coverage_manifest_serde_roundtrip() {
        let manifest = CoverageManifest {
            run_id: shiplog::ids::RunId("test-run".into()),
            generated_at: chrono::Utc::now(),
            user: "testuser".into(),
            window: window(),
            mode: "merged".into(),
            sources: vec!["github".into()],
            slices: vec![CoverageSlice {
                window: window(),
                query: "author:testuser".into(),
                total_count: 5,
                fetched: 5,
                incomplete_results: None,
                notes: vec![],
            }],
            warnings: vec!["test warning".into()],
            completeness: Completeness::Partial,
        };
        let json = serde_json::to_string(&manifest).unwrap();
        let back: CoverageManifest = serde_json::from_str(&json).unwrap();
        assert_eq!(manifest, back);
    }
}
