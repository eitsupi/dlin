//! Gaps a caller accepts by reason code and namespace, as given on the
//! command line, and the verdict of a report under them.

use std::fmt;

use serde::Serialize;

use super::ImpactReport;
use super::exploration::{DependencyPolicy, NamespaceMatch};
use crate::graph::dependency::DependencyReasonCode;
use crate::graph::exploration::ExplorationKind;

/// The reason codes a rule can name: those whose reasons carry a namespace.
pub const NAMESPACED_REASON_CODES: &[DependencyReasonCode] = &[
    DependencyReasonCode::BundledDispatchAssumption,
    DependencyReasonCode::BundledMacro,
    DependencyReasonCode::PackageMacroUnavailable,
    DependencyReasonCode::PackageNotInstalled,
    DependencyReasonCode::UnsupportedDispatch,
    DependencyReasonCode::UnsupportedMacroNamespace,
];

/// A rule accepting the reasons of one code that name exactly one namespace.
///
/// The namespace is the name written in the call, such as `dbt` in
/// `dbt.type_string()`, not the package that owns the macro the call selects.
///
/// A rule is built by [`PolicyRule::reason`] or [`PolicyRule::parse`], which
/// check it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct PolicyRule(Rule);

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Rule {
    Reason {
        code: DependencyReasonCode,
        namespace: String,
    },
}

impl PolicyRule {
    fn sort_key(&self) -> (&'static str, &str) {
        match &self.0 {
            Rule::Reason { code, namespace } => (code.as_str(), namespace),
        }
    }
}

impl PartialOrd for PolicyRule {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Rules are ordered by the name of the code, then the namespace.
impl Ord for PolicyRule {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.sort_key().cmp(&other.sort_key())
    }
}

/// Why a rule was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcceptGapError {
    /// Not of the form `CODE:NAMESPACE`.
    Syntax(String),
    /// Not a reason code.
    UnknownCode(String),
    /// A reason code whose reasons name no namespace.
    CodeWithoutNamespace(DependencyReasonCode),
    /// An empty namespace, or one with whitespace, `:` or `*`.
    InvalidNamespace(String),
}

fn namespaced_codes() -> String {
    NAMESPACED_REASON_CODES
        .iter()
        .map(|code| code.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

impl fmt::Display for AcceptGapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Syntax(value) => write!(f, "expected CODE:NAMESPACE, got '{value}'"),
            Self::UnknownCode(code) => write!(
                f,
                "unknown reason code '{code}'; expected one of: {}",
                namespaced_codes()
            ),
            Self::CodeWithoutNamespace(code) => write!(
                f,
                "reason code '{}' has no namespace; expected one of: {}",
                code.as_str(),
                namespaced_codes()
            ),
            Self::InvalidNamespace(namespace) => write!(
                f,
                "invalid namespace '{namespace}': it must be nonempty, without whitespace, ':' or '*'"
            ),
        }
    }
}

impl std::error::Error for AcceptGapError {}

impl PolicyRule {
    /// A rule for reasons of `code` naming exactly `namespace`. Matching is
    /// case-sensitive. A namespace no project uses is still a valid rule.
    pub fn reason(code: &str, namespace: &str) -> Result<Self, AcceptGapError> {
        let parsed = DependencyReasonCode::ALL
            .iter()
            .copied()
            .find(|known| known.as_str() == code)
            .ok_or_else(|| AcceptGapError::UnknownCode(code.to_string()))?;
        if !NAMESPACED_REASON_CODES.contains(&parsed) {
            return Err(AcceptGapError::CodeWithoutNamespace(parsed));
        }
        if namespace.is_empty()
            || namespace
                .chars()
                .any(|c| c.is_whitespace() || c == ':' || c == '*')
        {
            return Err(AcceptGapError::InvalidNamespace(namespace.to_string()));
        }
        Ok(Self(Rule::Reason {
            code: parsed,
            namespace: namespace.to_string(),
        }))
    }

    /// Parse `CODE:NAMESPACE`, as given to `--accept-gap`.
    pub fn parse(value: &str) -> Result<Self, AcceptGapError> {
        let (code, namespace) = value
            .split_once(':')
            .ok_or_else(|| AcceptGapError::Syntax(value.to_string()))?;
        Self::reason(code, namespace)
    }
}

/// The rules a caller gave, sorted by code and namespace with duplicates
/// removed. The default has no rule and accepts no gap.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct GapAcceptance {
    rules: Vec<PolicyRule>,
}

impl GapAcceptance {
    pub fn new(rules: impl IntoIterator<Item = PolicyRule>) -> Self {
        let mut rules: Vec<_> = rules.into_iter().collect();
        rules.sort();
        rules.dedup();
        Self { rules }
    }

    /// The normalized rules.
    pub fn rules(&self) -> &[PolicyRule] {
        &self.rules
    }

    /// The policy the rules stand for.
    pub fn policy(&self) -> DependencyPolicy {
        self.rules
            .iter()
            .fold(DependencyPolicy::deny_all(), |policy, rule| match &rule.0 {
                Rule::Reason { code, namespace } => {
                    policy.allow_reason(*code, NamespaceMatch::Exact(namespace.clone()))
                }
            })
    }

    /// The verdict of `report` under the rules.
    pub fn evaluate<'a>(&'a self, report: &ImpactReport) -> PolicyVerdict<'a> {
        let policy = self.policy();
        let unaccepted_gaps = report
            .exploration()
            .iter()
            .filter(|exploration| exploration.kind() == ExplorationKind::ModelDependency)
            .flat_map(|exploration| exploration.gaps())
            .filter(|gap| !policy.accepts_gap(gap))
            .count();
        PolicyVerdict {
            rules: &self.rules,
            acceptable: report.is_acceptable_under(&policy),
            unaccepted_gaps,
        }
    }
}

/// Whether a report is acceptable under a caller's rules.
///
/// Accepting gaps is a decision to proceed despite the risk they describe.
/// It does not prove that a change has no impact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PolicyVerdict<'a> {
    /// The rules applied, including those that matched nothing.
    pub rules: &'a [PolicyRule],
    /// Every gap of the model dependency exploration is accepted. False
    /// when the search did not run, even with no unaccepted gap.
    pub acceptable: bool,
    /// The number of gaps of the model dependency exploration not accepted.
    /// A gap with several reasons counts once.
    pub unaccepted_gaps: usize,
}
