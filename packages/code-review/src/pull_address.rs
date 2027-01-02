//! Web addresses of pull requests, read without knowing the forge.
//!
//! A number alone names a pull request of whichever repository is asked; an address names its
//! host and repository too. Reading them is what keeps `…/other/project/pull/12` from opening
//! pull request 12 of the repository at hand.

use bcode_code_review_models::ReviewSourcePullsListResponse;
use std::fmt;

/// Path segments that come before a pull request's number.
const MARKERS: [&str; 4] = ["pull", "pulls", "merge_requests", "pull-requests"];

/// The pull request a web address names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullAddress {
    /// Host (with its port, when it has one), in lower case and without `www.`.
    pub host: String,
    /// Path of the repository on the host (`owner/name`), as written.
    pub repository: String,
    /// Number.
    pub number: u64,
}

impl fmt::Display for PullAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}#{}", self.host, self.repository, self.number)
    }
}

impl PullAddress {
    /// Read `https://host/owner/name/pull/12`, optionally with more path, a query, or a fragment.
    /// Without a segment that says "pull request", the last number of the path is the number.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let (_, rest) = text.trim().split_once("://")?;
        let rest = rest.split(['?', '#']).next()?;
        let (authority, path) = rest.split_once('/')?;
        let host = authority
            .rsplit('@')
            .next()
            .unwrap_or(authority)
            .to_ascii_lowercase();
        let host = host.strip_prefix("www.").unwrap_or(&host).to_owned();
        let segments: Vec<&str> = path
            .split('/')
            .filter(|segment| !segment.is_empty())
            .collect();
        let number_at = |index: usize| {
            segments
                .get(index)
                .and_then(|segment| segment.parse::<u64>().ok())
                .filter(|number| *number > 0)
        };
        let marked = (0..segments.len())
            .filter(|index| MARKERS.contains(&segments[*index]))
            .find_map(|index| Some((index, number_at(index + 1)?)));
        let (end, number) = marked.or_else(|| {
            (0..segments.len())
                .rev()
                .find_map(|index| Some((index, number_at(index)?)))
        })?;
        let mut repository = &segments[..end];
        // GitLab writes `group/name/-/merge_requests/8`.
        if let [before @ .., "-"] = repository {
            repository = before;
        }
        if host.is_empty() || repository.is_empty() {
            return None;
        }
        Some(Self {
            host,
            repository: repository.join("/"),
            number,
        })
    }

    /// Whether both name the same pull request (hosts and repositories ignore case).
    #[must_use]
    pub fn same(&self, other: &Self) -> bool {
        self.number == other.number
            && self.host == other.host
            && self.repository.eq_ignore_ascii_case(&other.repository)
    }

    /// Whether provider repository `identifier` (`owner/name`, or `host/owner/name`) can be the
    /// one the address names. An identifier without a host is compared by its path alone.
    #[must_use]
    pub fn in_repository(&self, identifier: &str) -> bool {
        identifier.eq_ignore_ascii_case(&self.repository)
            || identifier.eq_ignore_ascii_case(&format!("{}/{}", self.host, self.repository))
    }

    /// Whether `listed` answers for the pull request the address names, and not for another one
    /// with its number.
    #[must_use]
    pub fn answered_by(&self, listed: &ReviewSourcePullsListResponse) -> bool {
        let in_repository = self.in_repository(&listed.repository)
            || listed
                .asked_as
                .as_deref()
                .is_some_and(|name| self.in_repository(name));
        listed
            .pulls
            .iter()
            .all(|pull| match pull.url.as_deref().and_then(Self::parse) {
                // A renamed repository answers with its new address on the same host.
                Some(url) => self.same(&url) || (in_repository && self.host == url.host),
                None => in_repository && pull.number == self.number,
            })
            && (in_repository || !listed.pulls.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_code_review_models::PullRequestSummary;

    fn address(text: &str) -> Option<(String, String, u64)> {
        PullAddress::parse(text).map(|address| (address.host, address.repository, address.number))
    }

    fn named(host: &str, repository: &str, number: u64) -> (String, String, u64) {
        (host.to_owned(), repository.to_owned(), number)
    }

    #[test]
    fn addresses_name_host_repository_and_number() {
        for text in [
            "https://github.com/o/r/pull/12",
            " https://www.GitHub.com/o/r/pull/12/files?w=1#diff-3 ",
            "http://user@github.com/o/r/pull/12/commits/34",
        ] {
            assert_eq!(
                address(text),
                Some(named("github.com", "o/r", 12)),
                "{text}"
            );
        }
        assert_eq!(
            address("https://git.test:8443/a/b/c/-/merge_requests/8#note"),
            Some(named("git.test:8443", "a/b/c", 8))
        );
        // A repository named by a number is not the pull request.
        assert_eq!(
            address("https://github.com/o/2048/pull/12"),
            Some(named("github.com", "o/2048", 12))
        );
        assert_eq!(
            address("https://review.test/o/r/12"),
            Some(named("review.test", "o/r", 12))
        );
        for text in [
            "12",
            "https://github.com/o/r",
            "https://github.com/o/r/pull/0",
        ] {
            assert_eq!(address(text), None, "{text}");
        }
    }

    #[test]
    fn an_answer_for_another_repository_is_not_the_addresses() {
        let wanted = PullAddress::parse("https://github.com/other/project/pull/12").unwrap();
        let answer = |repository: &str, url: Option<&str>| ReviewSourcePullsListResponse {
            repository: repository.to_owned(),
            asked_as: None,
            default_branch: None,
            pulls: vec![PullRequestSummary {
                number: 12,
                title: String::new(),
                author: None,
                base_branch: "main".to_owned(),
                head_branch: "topic".to_owned(),
                head_oid: String::new(),
                base_oid: None,
                review_requested_from_me: false,
                draft: false,
                updated: None,
                url: url.map(str::to_owned),
            }],
            truncated: false,
        };
        let here = "https://github.com/octo/hello/pull/12";
        assert!(!wanted.answered_by(&answer("octo/hello", Some(here))));
        assert!(!wanted.answered_by(&answer("octo/hello", None)));
        assert!(wanted.answered_by(&answer("Other/Project", None)));
        assert!(wanted.answered_by(&answer(
            "other/project",
            Some("https://github.com/Other/Project/pull/12")
        )));
        // The same path on another host is another repository.
        assert!(!wanted.answered_by(&answer(
            "other/project",
            Some("https://ghe.test/other/project/pull/12")
        )));
        let mut nothing = answer("octo/hello", None);
        nothing.pulls.clear();
        assert!(!wanted.answered_by(&nothing));
        nothing.repository = "other/project".to_owned();
        assert!(wanted.answered_by(&nothing));
        // A provider that knows both names of a renamed repository says so.
        let mut renamed = answer("octo/hello", Some(here));
        renamed.asked_as = Some("other/project".to_owned());
        assert!(wanted.answered_by(&renamed));
    }
}
