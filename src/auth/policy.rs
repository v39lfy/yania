//! Page-level authorization engine (`architecture.md` §3).
//!
//! All access control decisions funnel through here:
//! - exact `All` / `Group` / `File` matching with default-deny and pure allow-list union
//! - compilation of readable rules into a LanceDB SQL predicate (byte-range, never `LIKE`)
//! - recursive directory-tree pruning so unauthorized groups are invisible
//!
//! Paths are always normalized relative POSIX paths (`a/b.md`).

use serde::{Deserialize, Serialize};

use crate::catalog::CatalogTreeNode;
use crate::error::{Result, YaniaError};
use crate::fs::{is_markdown_rel_path, normalize_rel_path};
use crate::store::escape_sql_string;

/// Permission actions (`architecture.md` §3.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Read,
    Write,
    Delete,
    Admin,
}

impl Action {
    pub fn as_str(self) -> &'static str {
        match self {
            Action::Read => "read",
            Action::Write => "write",
            Action::Delete => "delete",
            Action::Admin => "admin",
        }
    }
}

/// Scope of an ACL rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "path", rename_all = "lowercase")]
pub enum ScopeType {
    /// Entire knowledge base. Path is always `""`.
    All,
    /// A wiki group: its same-named index note plus every descendant file.
    Group(String),
    /// A single Markdown file.
    File(String),
}

impl ScopeType {
    pub fn type_str(&self) -> &'static str {
        match self {
            ScopeType::All => "all",
            ScopeType::Group(_) => "group",
            ScopeType::File(_) => "file",
        }
    }

    /// Raw `scope_path` column value (`""` for `All`).
    pub fn path(&self) -> &str {
        match self {
            ScopeType::All => "",
            ScopeType::Group(p) | ScopeType::File(p) => p,
        }
    }
}

/// Allow / Deny effect (`architecture.md` §3.3). Deny always wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effect {
    Allow,
    Deny,
}

impl Effect {
    pub fn as_str(self) -> &'static str {
        match self {
            Effect::Allow => "allow",
            Effect::Deny => "deny",
        }
    }
}

/// One ACL rule row for a `Bot`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AclRule {
    /// `"allow"` or `"deny"`; deny rules always take precedence.
    pub effect: Effect,
    pub scope: ScopeType,
    pub can_read: bool,
    pub can_write: bool,
    pub can_delete: bool,
}

impl AclRule {
    /// Backwards-compatible constructor: an `Allow` rule.
    pub fn new(scope: ScopeType, can_read: bool, can_write: bool, can_delete: bool) -> Self {
        Self::with_effect(Effect::Allow, scope, can_read, can_write, can_delete)
    }

    pub fn with_effect(
        effect: Effect,
        scope: ScopeType,
        can_read: bool,
        can_write: bool,
        can_delete: bool,
    ) -> Self {
        Self {
            effect,
            scope,
            can_read,
            can_write,
            can_delete,
        }
    }

    pub fn allows(&self, action: Action) -> bool {
        match action {
            Action::Read => self.can_read,
            Action::Write => self.can_write,
            Action::Delete => self.can_delete,
            Action::Admin => false,
        }
    }

    /// Whether this rule's scope contains `target` (already normalized).
    pub fn matches(&self, target: &str) -> bool {
        match &self.scope {
            ScopeType::All => true,
            ScopeType::File(p) => target == p,
            ScopeType::Group(g) => group_matches(g, target),
        }
    }
}

fn strip_md_ext_lower(path: &str) -> Option<&str> {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".md") {
        Some(&path[..path.len() - 3])
    } else if lower.ends_with(".markdown") {
        Some(&path[..path.len() - 9])
    } else {
        None
    }
}

/// `Group(g)` matches `g.md` / `g.markdown` (case-insensitive extensions) and every descendant
/// `g/...`. It must **not** match siblings like `g-old.md` or `g2/x.md`.
pub fn group_matches(group: &str, target: &str) -> bool {
    if group.is_empty() || target.is_empty() {
        return false;
    }
    // Same-named index note (`<group>.md` / `<group>.markdown`, extension case-insensitive).
    if let Some(stem) = strip_md_ext_lower(target) {
        if stem.eq_ignore_ascii_case(group) {
            return true;
        }
    }
    // Descendants: `group/...`. Requiring the `/` immediately after `group` is what keeps
    // sibling prefixes (`group-old.md`, `group2/x.md`) from matching.
    target
        .strip_prefix(group)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// Stateless policy evaluator.
pub struct PolicyEngine;

impl PolicyEngine {
    /// Deny-overrides evaluation (`architecture.md` §3.3):
    /// any matching `Deny` rule covering `action` returns `false`; otherwise any matching
    /// `Allow` rule returns `true`; otherwise default deny.
    pub fn is_allowed(rules: &[AclRule], target: &str, action: Action) -> bool {
        if rules
            .iter()
            .any(|rule| rule.effect == Effect::Deny && rule.allows(action) && rule.matches(target))
        {
            return false;
        }
        rules
            .iter()
            .any(|rule| rule.effect == Effect::Allow && rule.allows(action) && rule.matches(target))
    }

    /// Validate and normalize an admin-supplied scope.
    pub fn validate_scope(scope_type: &str, scope_path: &str) -> Result<ScopeType> {
        match scope_type.trim().to_ascii_lowercase().as_str() {
            "all" => {
                if !scope_path.trim().is_empty() {
                    return Err(YaniaError::InvalidPath(
                        scope_path.to_string(),
                        "scope `all` must have an empty path".into(),
                    ));
                }
                Ok(ScopeType::All)
            }
            "group" => {
                if scope_path.trim().is_empty() {
                    return Err(YaniaError::InvalidPath(
                        String::new(),
                        "scope `group` requires a path".into(),
                    ));
                }
                let norm = normalize_rel_path(scope_path)?;
                if is_markdown_rel_path(&norm) {
                    return Err(YaniaError::InvalidPath(
                        norm,
                        "scope `group` must not carry a .md/.markdown suffix".into(),
                    ));
                }
                Ok(ScopeType::Group(norm))
            }
            "file" => {
                let norm = normalize_rel_path(scope_path)?;
                if !is_markdown_rel_path(&norm) {
                    return Err(YaniaError::InvalidPath(
                        norm,
                        "scope `file` must be a .md/.markdown path".into(),
                    ));
                }
                Ok(ScopeType::File(norm))
            }
            other => Err(YaniaError::Config(format!(
                "unknown ACL scope type '{other}', expected all|group|file"
            ))),
        }
    }

    /// Compile the `Allow` side into a single LanceDB predicate. `None` means unrestricted
    /// (an `All` read grant). Byte ranges avoid `LIKE` and sibling-prefix false matches.
    pub fn compile_allow_predicate(rules: &[AclRule]) -> Option<String> {
        let mut clauses: Vec<String> = Vec::new();
        for rule in rules {
            if rule.effect != Effect::Allow || !rule.can_read {
                continue;
            }
            match &rule.scope {
                ScopeType::All => return None,
                ScopeType::File(p) => {
                    clauses.push(format!("rel_path = '{}'", escape_sql_string(p)));
                }
                ScopeType::Group(g) => {
                    let escaped = escape_sql_string(g);
                    clauses.push(format!(
                        "((rel_path >= '{escaped}.' AND rel_path < '{escaped}/') \
                         OR (rel_path >= '{escaped}/' AND rel_path < '{escaped}0'))"
                    ));
                }
            }
        }
        Some(if clauses.is_empty() {
            "(rel_path = '')".to_string()
        } else {
            format!("({})", clauses.join(" OR "))
        })
    }

    /// Compile the `Deny` side for `NOT (...)`. Group denial lists the two exact homepage names
    /// instead of the wide [`g.`, `g/`) byte range: under `NOT`, that range would also deny
    /// legitimate siblings such as `g.v2.md` or `g-old.md`. Unusual-case extensions (`.MD`) are
    /// caught by the in-memory post-check.
    pub fn compile_deny_predicate(rules: &[AclRule]) -> Option<String> {
        let mut clauses: Vec<String> = Vec::new();
        for rule in rules {
            if rule.effect != Effect::Deny || !rule.can_read {
                continue;
            }
            match &rule.scope {
                ScopeType::All => return Some("1 = 1".to_string()),
                ScopeType::File(p) => {
                    clauses.push(format!("rel_path = '{}'", escape_sql_string(p)));
                }
                ScopeType::Group(g) => {
                    let escaped = escape_sql_string(g);
                    clauses.push(format!(
                        "(rel_path = '{escaped}.md' OR rel_path = '{escaped}.markdown' \
                         OR (rel_path >= '{escaped}/' AND rel_path < '{escaped}0'))"
                    ));
                }
            }
        }
        if clauses.is_empty() {
            None
        } else {
            Some(format!("({})", clauses.join(" OR ")))
        }
    }

    /// Backwards-compatible allow-only compiler.
    pub fn compile_read_predicate(rules: &[AclRule]) -> Option<String> {
        Self::compile_allow_predicate(rules)
    }

    /// Whether the rules grant at least one read permission anywhere.
    pub fn has_any_read(rules: &[AclRule]) -> bool {
        rules
            .iter()
            .any(|r| r.effect == Effect::Allow && r.can_read)
    }

    /// Recursively prune a catalog tree so unauthorized names never leave the server.
    ///
    /// - files are kept only when readable
    /// - a group's index note is dropped when unreadable
    /// - a group is kept only when it still has an index note or any surviving child
    pub fn prune_tree<F>(nodes: Vec<CatalogTreeNode>, can_read: &F) -> Vec<CatalogTreeNode>
    where
        F: Fn(&str) -> bool,
    {
        let mut out = Vec::new();
        for mut node in nodes {
            if node.kind == "file" {
                let keep = node.path.as_deref().is_some_and(can_read);
                if keep {
                    out.push(node);
                }
                continue;
            }
            node.children = Self::prune_tree(node.children, can_read);
            if node.index_path.as_deref().is_some_and(can_read) {
                // keep index id/path
            } else {
                node.index_id = None;
                node.index_path = None;
            }
            if node.index_path.is_some() || !node.children.is_empty() {
                out.push(node);
            }
        }
        out
    }
}

/// Compiled read filter attached to a single search/list request.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ReadScopeFilter {
    /// SQL predicate to `AND` with the query, or `None` for unrestricted.
    pub predicate: Option<String>,
    /// No readable rule at all: return an empty result without touching LanceDB.
    pub deny_all: bool,
    /// Readable rules, used for defense-in-depth post-filtering.
    pub rules: Vec<AclRule>,
    /// Set when this filter is the intersection of several independent rule sets (Bot
    /// ceiling). `allows` must satisfy every set, even though SQL already uses `AND`.
    conjuncts: Vec<Vec<AclRule>>,
}

impl ReadScopeFilter {
    pub fn unrestricted() -> Self {
        Self::default()
    }

    /// A filter that matches nothing (disabled/deleted bot or owner).
    pub fn deny_everything() -> Self {
        Self {
            predicate: Some("(rel_path = '')".to_string()),
            deny_all: true,
            rules: Vec::new(),
            conjuncts: Vec::new(),
        }
    }

    pub fn from_rules(rules: &[AclRule]) -> Self {
        let readable: Vec<AclRule> = rules.iter().filter(|r| r.can_read).cloned().collect();
        let allows: Vec<AclRule> = readable
            .iter()
            .filter(|r| r.effect == Effect::Allow)
            .cloned()
            .collect();
        let denies: Vec<AclRule> = readable
            .iter()
            .filter(|r| r.effect == Effect::Deny)
            .cloned()
            .collect();
        // No readable allow anywhere, or an explicit `Deny All`: nothing can be read.
        if allows.is_empty() || denies.iter().any(|r| matches!(r.scope, ScopeType::All)) {
            return Self {
                predicate: Some("(rel_path = '')".to_string()),
                deny_all: true,
                rules: readable,
                conjuncts: Vec::new(),
            };
        }
        let allow_sql = PolicyEngine::compile_allow_predicate(&allows);
        let deny_sql = PolicyEngine::compile_deny_predicate(&denies);
        let predicate = match (allow_sql, deny_sql) {
            (None, None) => None,
            (Some(allow), None) => Some(allow),
            (None, Some(deny)) => Some(format!("NOT ({deny})")),
            (Some(allow), Some(deny)) => Some(format!("({allow}) AND NOT ({deny})")),
        };
        Self {
            predicate,
            deny_all: false,
            rules: readable,
            conjuncts: Vec::new(),
        }
    }

    /// Combine two independent scopes with SQL `AND`. Used for the Bot permission ceiling:
    /// `Effective(Bot) = Effective(Owner) AND Policy(Bot)`.
    pub fn and(mut self, other: ReadScopeFilter) -> ReadScopeFilter {
        if self.deny_all || other.deny_all {
            self.deny_all = true;
            self.predicate = Some("(rel_path = '')".to_string());
            self.rules.extend(other.rules);
            self.conjuncts.clear();
            return self;
        }
        let mut sets: Vec<Vec<AclRule>> = Vec::new();
        if self.conjuncts.is_empty() {
            sets.push(std::mem::take(&mut self.rules));
        } else {
            sets.append(&mut self.conjuncts);
        }
        if other.conjuncts.is_empty() {
            sets.push(other.rules);
        } else {
            sets.extend(other.conjuncts);
        }
        self.conjuncts = sets;
        self.rules = self.conjuncts.iter().flatten().cloned().collect();
        let predicate = match (self.predicate.take(), other.predicate) {
            (None, None) => None,
            (Some(a), None) | (None, Some(a)) => Some(a),
            (Some(a), Some(b)) => Some(format!("({a}) AND ({b})")),
        };
        self.predicate = predicate;
        self
    }

    /// Defense-in-depth: re-check one returned path against the same rules in memory.
    pub fn allows(&self, rel_path: &str) -> bool {
        if self.deny_all {
            return false;
        }
        if self.conjuncts.is_empty() && self.predicate.is_none() && self.rules.is_empty() {
            // Unrestricted filter.
            return true;
        }
        if !self.conjuncts.is_empty() {
            // The Bot ceiling is an intersection, not a union of the two rule sets.
            return self
                .conjuncts
                .iter()
                .all(|rules| PolicyEngine::is_allowed(rules, rel_path, Action::Read));
        }
        PolicyEngine::is_allowed(&self.rules, rel_path, Action::Read)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(scope: ScopeType) -> AclRule {
        AclRule::new(scope, true, false, false)
    }

    #[test]
    fn group_matches_index_descendants_and_not_siblings() {
        let r = rule(ScopeType::Group("docs/design".into()));
        assert!(r.matches("docs/design.md"));
        assert!(r.matches("docs/design.markdown"));
        assert!(r.matches("docs/design.MD"));
        assert!(r.matches("docs/design/v1.md"));
        assert!(r.matches("docs/design/sub/a.md"));
        // Sibling-prefix false positives must not match.
        assert!(!r.matches("docs/design-old.md"));
        assert!(!r.matches("docs/design2/a.md"));
        assert!(!r.matches("docs/designx.md"));
    }

    #[test]
    fn file_scope_is_exact() {
        let r = rule(ScopeType::File("docs/a.md".into()));
        assert!(r.matches("docs/a.md"));
        assert!(!r.matches("docs/a.MD"));
        assert!(!r.matches("docs/a.md.bak.md"));
    }

    #[test]
    fn all_scope_matches_everything() {
        let r = rule(ScopeType::All);
        assert!(r.matches("anything/at/all.md"));
    }

    #[test]
    fn default_deny_and_union() {
        let rules = vec![
            AclRule::new(ScopeType::Group("a".into()), true, false, false),
            AclRule::new(ScopeType::File("b.md".into()), false, true, false),
        ];
        assert!(PolicyEngine::is_allowed(&rules, "a/x.md", Action::Read));
        assert!(!PolicyEngine::is_allowed(&rules, "a/x.md", Action::Write));
        assert!(PolicyEngine::is_allowed(&rules, "b.md", Action::Write));
        assert!(!PolicyEngine::is_allowed(&rules, "b.md", Action::Read));
        assert!(!PolicyEngine::is_allowed(&rules, "c.md", Action::Read));
        assert!(!PolicyEngine::is_allowed(&[], "a.md", Action::Read));
    }

    #[test]
    fn predicate_uses_byte_range_and_escapes_quotes() {
        let rules = vec![
            rule(ScopeType::Group("docs/it's".into())),
            rule(ScopeType::File("a'b.md".into())),
        ];
        let pred = PolicyEngine::compile_read_predicate(&rules).unwrap();
        assert!(pred.contains("rel_path >= 'docs/it''s.'"), "{pred}");
        assert!(pred.contains("rel_path >= 'docs/it''s/'"), "{pred}");
        assert!(pred.contains("rel_path < 'docs/it''s0'"), "{pred}");
        assert!(pred.contains("rel_path = 'a''b.md'"), "{pred}");
        assert!(!pred.contains("LIKE"));
    }

    #[test]
    fn predicate_all_means_unrestricted_and_none_means_empty() {
        assert!(PolicyEngine::compile_read_predicate(&[rule(ScopeType::All)]).is_none());
        let none = PolicyEngine::compile_read_predicate(&[]).unwrap();
        assert_eq!(none, "(rel_path = '')");

        let scope = ReadScopeFilter::from_rules(&[]);
        assert!(scope.deny_all);
        assert!(!scope.allows("a.md"));
        let all = ReadScopeFilter::from_rules(&[rule(ScopeType::All)]);
        assert!(!all.deny_all && all.allows("anything.md"));
    }

    #[test]
    fn validate_scope_rules() {
        assert_eq!(
            PolicyEngine::validate_scope("all", "").unwrap(),
            ScopeType::All
        );
        assert!(PolicyEngine::validate_scope("all", "x").is_err());
        assert_eq!(
            PolicyEngine::validate_scope("group", "docs/design").unwrap(),
            ScopeType::Group("docs/design".into())
        );
        assert!(PolicyEngine::validate_scope("group", "docs/design.md").is_err());
        assert!(PolicyEngine::validate_scope("file", "docs/a.md").is_ok());
        assert!(PolicyEngine::validate_scope("file", "docs/a.txt").is_err());
        assert!(PolicyEngine::validate_scope("file", "../a.md").is_err());
    }

    #[test]
    fn deny_always_wins_over_allow() {
        let rules = vec![
            AclRule::new(ScopeType::All, true, true, false),
            AclRule::with_effect(
                Effect::Deny,
                ScopeType::Group("private".into()),
                true,
                true,
                true,
            ),
            AclRule::new(
                ScopeType::File("private/secret.md".into()),
                true,
                false,
                false,
            ),
        ];
        assert!(PolicyEngine::is_allowed(
            &rules,
            "design/auth.md",
            Action::Read
        ));
        assert!(!PolicyEngine::is_allowed(
            &rules,
            "private/secret.md",
            Action::Read
        ));
        assert!(!PolicyEngine::is_allowed(
            &rules,
            "private/other.md",
            Action::Write
        ));
        assert!(!PolicyEngine::is_allowed(
            &rules,
            "private/secret.md",
            Action::Read
        ));
        let scope = ReadScopeFilter::from_rules(&rules);
        assert!(!scope.deny_all);
        assert!(!scope.allows("private/secret.md"));
        assert!(scope.allows("design/auth.md"));
    }

    #[test]
    fn deny_predicate_does_not_kill_sibling_files() {
        let rules = vec![
            AclRule::new(ScopeType::All, true, false, false),
            AclRule::with_effect(
                Effect::Deny,
                ScopeType::Group("design".into()),
                true,
                false,
                false,
            ),
        ];
        let scope = ReadScopeFilter::from_rules(&rules);
        let pred = scope.predicate.as_deref().unwrap();
        // Exact homepage names, not the wide `design.`-`design/` range.
        assert!(pred.contains("rel_path = 'design.md'"), "{pred}");
        assert!(pred.contains("rel_path = 'design.markdown'"), "{pred}");
        assert!(!pred.contains("design.v2.md"), "{pred}");
        assert!(!pred.contains("rel_path >= 'design.'"), "{pred}");
        assert!(!scope.allows("design/a.md"));
        // A sibling whose name shares the prefix must remain readable.
        assert!(scope.allows("design.v2.md"));
        assert!(scope.allows("design-old.md"));
    }

    #[test]
    fn deny_all_short_circuits() {
        let rules = vec![
            AclRule::new(ScopeType::All, true, true, true),
            AclRule::with_effect(Effect::Deny, ScopeType::All, true, false, false),
        ];
        let scope = ReadScopeFilter::from_rules(&rules);
        assert!(scope.deny_all);
        assert!(!scope.allows("anything.md"));
    }

    #[test]
    fn bot_ceilings_combine_with_and() {
        let owner = ReadScopeFilter::from_rules(&[AclRule::new(
            ScopeType::Group("design".into()),
            true,
            true,
            false,
        )]);
        let bot = ReadScopeFilter::from_rules(&[AclRule::new(ScopeType::All, true, false, false)]);
        let combined = owner.and(bot);
        let pred = combined.predicate.as_deref().unwrap();
        assert!(pred.contains("design"));
        assert!(!combined.deny_all);
        assert!(combined.allows("design/a.md"));
        assert!(
            !combined.allows("guide.md"),
            "ceiling must be an intersection"
        );
        let empty = ReadScopeFilter::from_rules(&[]);
        assert!(
            ReadScopeFilter::from_rules(&[AclRule::new(ScopeType::All, true, false, false)])
                .and(empty)
                .deny_all
        );
    }

    #[test]
    fn tree_pruning_hides_unauthorized_groups() {
        let nodes = vec![
            CatalogTreeNode {
                id: 1,
                kind: "group",
                name: "secret".into(),
                path: None,
                index_id: Some(10),
                index_path: Some("secret.md".into()),
                children: vec![CatalogTreeNode {
                    id: 11,
                    kind: "file",
                    name: "x.md".into(),
                    path: Some("secret/x.md".into()),
                    index_id: None,
                    index_path: None,
                    children: vec![],
                }],
            },
            CatalogTreeNode {
                id: 2,
                kind: "group",
                name: "open".into(),
                path: None,
                index_id: None,
                index_path: None,
                children: vec![CatalogTreeNode {
                    id: 21,
                    kind: "file",
                    name: "a.md".into(),
                    path: Some("open/a.md".into()),
                    index_id: None,
                    index_path: None,
                    children: vec![],
                }],
            },
            CatalogTreeNode {
                id: 3,
                kind: "file",
                name: "root.md".into(),
                path: Some("root.md".into()),
                index_id: None,
                index_path: None,
                children: vec![],
            },
        ];
        let pruned = PolicyEngine::prune_tree(nodes, &|p| p.starts_with("open/"));
        assert_eq!(pruned.len(), 1);
        assert_eq!(pruned[0].name, "open");
        assert_eq!(pruned[0].children.len(), 1);
    }
}
