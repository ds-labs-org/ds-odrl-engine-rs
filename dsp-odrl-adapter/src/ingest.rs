//! Maps an expanded ODRL policy node (`jsonld::expand`) onto `engine`'s
//! Section 5.2 wire shape. See this crate's README for the scope boundary.
//!
//! Two naming conventions this module applies, both deliberate and both
//! visible in every test below:
//!
//! - **Vocabulary terms are compacted out of the ODRL namespace.** An
//!   action, a policy class and a `leftOperand` are *vocabulary*, so
//!   `http://www.w3.org/ns/odrl/2/use` becomes `use` and
//!   `http://www.w3.org/ns/odrl/2/dateTime` becomes `dateTime`. That is
//!   what makes an ingested policy line up with the vocabulary the rest of
//!   this workspace already uses (`engine`'s own Section 5.2 example,
//!   `compliance-runner`'s `base_action_vocabulary`,
//!   `profile-interpreter/examples/odrl-2.2-common-actions.ttl`), and with
//!   the flat claim-map keys `engine::Claims` is built from. An IRI outside
//!   the ODRL namespace is left exactly as written.
//! - **A `rightOperand` is never compacted.** It is *data* — the value a
//!   host claim is compared against — not vocabulary, so it is carried
//!   byte for byte, including a literal that happens to begin with
//!   `odrl:`.

use std::collections::BTreeSet;

use engine::claims::Claims;
use engine::constraint::{Constraint, Operator, MAX_CONSTRAINT_DEPTH};
use engine::decision::{ConflictStrategy, Rule, MAX_CONSEQUENCE_DEPTH};
use engine::profile::{Behaviour, DutyMode};
use engine::wire::{Request, RequestConfig, WireActionDecl, WirePolicy};

use crate::jsonld::{
    expand, expand_compound_rules, internalize_inverse_properties, Expanded, JsonLdError, Node,
    ODRL_NS,
};

/// `rdf:value`, which ODRL 2.2 uses to name the action inside an Action
/// node that also carries an `odrl:refinement`.
pub(crate) const RDF_VALUE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#value";

/// The ODRL classes this adapter recognizes as "this node is the policy".
/// `Policy` itself is included because a document may state only the
/// abstract class; it maps to `Set`, ODRL's own unrestricted subclass.
const POLICY_CLASSES: &[&str] = &[
    "Offer",
    "Agreement",
    "Set",
    "Policy",
    "Request",
    "Ticket",
    "Assertion",
    "Privacy",
];

/// One ingested DSP contract policy, plus everything this adapter had to
/// take verbatim, guess, or drop on the way — the same `{ value, warnings }`
/// shape `profile-interpreter::interpret` already returns, for the same
/// reason: an adapter that silently discards what it could not map is an
/// adapter you cannot audit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ingested {
    pub policy: WirePolicy,
    pub warnings: Vec<String>,
    /// Structural contradictions found in `policy` by [`detect_inconsistencies`]
    /// -- populated automatically, not a separate call a host has to
    /// remember to make, for the same audit-trail reason `warnings` already
    /// isn't optional. Paper (Molino-Peña, Slabbinck, García, Ruiz-Cortés,
    /// Esteves; NXDG 2026) §3.3.
    pub inconsistencies: Vec<Inconsistency>,
}

/// Which rule list an [`Inconsistency`] locates its rule(s) in -- a
/// permission, prohibition or obligation, and its index within
/// `WirePolicy.permissions`/`.prohibitions`/`.obligations` -- so a caller
/// can locate the offending rule the same way `engine`'s own `reason` trace
/// already locates one (`permission[0]`, `prohibition[1]`, …).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleSlot {
    Permission(usize),
    Prohibition(usize),
    Obligation(usize),
}

/// A structural contradiction found in an already-ingested `WirePolicy`,
/// per the paper's §3.3 inconsistency-detection pass -- checked here, not
/// against a claims-bearing `Request`: no evaluation and no host-supplied
/// claims are needed for any of the three, since each one is a property of
/// the policy's own rules alone.
///
/// **`WirePolicy.assignee` is policy-scoped, not per-rule, in this
/// engine's wire contract** (`engine::decision::Rule` has no
/// `assignee`/`assigner` field at all -- see `jsonld.rs`'s own N1 doc
/// comment for the same finding). The paper's own obligation-prohibition
/// and permission-prohibition checks both additionally require a matching
/// *assignee* (§3.3: "refer to the same assignee, action and asset"). Since
/// every rule in one `WirePolicy` shares the single policy-level assignee,
/// that half of the comparison is trivially always true within one policy,
/// so both checks below correctly reduce to comparing `(action, target)`
/// alone -- not a shortcut taken for convenience, but the literal
/// consequence of this adapter's wire model having one assignee slot, not
/// one per rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inconsistency {
    /// An obligation and a prohibition sharing the same action and target:
    /// a genuine, unconditional conflict, not resolvable by `odrl:conflict`,
    /// which only governs permission/prohibition (Information Model
    /// §2.10; this adapter's own `conflict_strategy_from` maps exactly
    /// `perm`/`prohibit`/`invalid`, none of which mention obligations).
    ObligationProhibitionConflict {
        obligation: RuleSlot,
        prohibition: RuleSlot,
        action: String,
        target: Option<String>,
    },
    /// A permission and a prohibition sharing the same action and target.
    /// Reported as a *potential* conflict, never an error -- the paper's
    /// own words: "since a policy may intentionally combine both and rely
    /// on the odrl:conflict strategy to resolve them." This check runs
    /// unconditionally, independent of whatever `WirePolicy.conflict`
    /// actually declares; it is diagnostic, not a veto -- ingestion never
    /// fails because of one, and a caller that wants "is this policy
    /// actually void" keeps reading that from `engine::decide` as it
    /// already does today.
    PermissionProhibitionPotentialConflict {
        permission: RuleSlot,
        prohibition: RuleSlot,
        action: String,
        target: Option<String>,
    },
    /// Within one rule's own top-level `constraints: Vec<Constraint>` --
    /// **not** descending into nested `odrl:and`/`odrl:or`/`odrl:xone` --
    /// two atomic constraints share the same `left_operand` and
    /// `Operator::Eq` but require different `right_operand`s, so the rule
    /// can never be satisfied (`claims.get(left_operand)` cannot equal two
    /// different values at once). A top-level entry that is itself a
    /// logical grouping (`and`/`or`/`xone`/`and_sequence` is `Some`,
    /// i.e. [`Constraint::is_logical`]) is excluded from this comparison
    /// rather than compared on its own defaulted, unused atomic fields.
    UnsatisfiableConstraint {
        rule: RuleSlot,
        left_operand: String,
        right_operands: (String, String),
    },
}

/// Structural inconsistency checks over an already-ingested `WirePolicy` --
/// see [`Inconsistency`]'s own doc comment for what each variant means and
/// why "same assignee" is free here. A `pub fn` in its own right, not
/// folded into `ingest_policy_value` alone, so a host that built a
/// `WirePolicy` some other way (hand-written, or via a future non-DSP
/// ingestion path) can still run the same checks without going through
/// this adapter's JSON-LD parsing at all.
///
/// **Sees only this one `WirePolicy`'s own directly-declared rules.** It
/// does not consider `odrl:inheritFrom`: an inherited prohibition is never
/// checked against a permission/obligation declared directly on the child
/// policy, even though this adapter does ingest `inheritFrom`
/// (`policy_from`, above) and `engine::wire::resolve_inherit_from` does
/// resolve it at evaluation time. This is paper-faithful -- the paper
/// itself defers inheritance resolution to future work -- but it does mean
/// `inconsistencies: []` on an inheriting policy is not "no conflict
/// anywhere it will ever be evaluated against", only "no conflict among
/// the rules this policy states itself".
pub fn detect_inconsistencies(policy: &WirePolicy) -> Vec<Inconsistency> {
    let mut out = Vec::new();

    for (oi, obligation) in policy.obligations.iter().enumerate() {
        for (pi, prohibition) in policy.prohibitions.iter().enumerate() {
            if obligation.action == prohibition.action
                && targets_collide(&obligation.target, &prohibition.target)
            {
                out.push(Inconsistency::ObligationProhibitionConflict {
                    obligation: RuleSlot::Obligation(oi),
                    prohibition: RuleSlot::Prohibition(pi),
                    action: obligation.action.clone(),
                    target: colliding_target(&obligation.target, &prohibition.target),
                });
            }
        }
    }

    for (pi, permission) in policy.permissions.iter().enumerate() {
        for (qi, prohibition) in policy.prohibitions.iter().enumerate() {
            if permission.action == prohibition.action
                && targets_collide(&permission.target, &prohibition.target)
            {
                out.push(Inconsistency::PermissionProhibitionPotentialConflict {
                    permission: RuleSlot::Permission(pi),
                    prohibition: RuleSlot::Prohibition(qi),
                    action: permission.action.clone(),
                    target: colliding_target(&permission.target, &prohibition.target),
                });
            }
        }
    }

    let all_rules = policy
        .permissions
        .iter()
        .enumerate()
        .map(|(i, r)| (RuleSlot::Permission(i), r))
        .chain(
            policy
                .prohibitions
                .iter()
                .enumerate()
                .map(|(i, r)| (RuleSlot::Prohibition(i), r)),
        )
        .chain(
            policy
                .obligations
                .iter()
                .enumerate()
                .map(|(i, r)| (RuleSlot::Obligation(i), r)),
        );
    for (slot, rule) in all_rules {
        out.extend(unsatisfiable_constraints_in(slot, &rule.constraints));
    }

    out
}

/// Whether an obligation/permission/prohibition/duty pair genuinely
/// collides on `target` -- `None` means "applies to every asset"
/// (`engine::decision::Rule::target_applies`'s own doc comment:
/// `self.target.as_deref().is_none_or(...)`), not "no asset", so it
/// collides with *every* concrete target the other side might name,
/// including `Some(_)`. Only `Some(x) != Some(y)` is a genuine mismatch.
fn targets_collide(a: &Option<String>, b: &Option<String>) -> bool {
    match (a, b) {
        (None, _) | (_, None) => true,
        (Some(x), Some(y)) => x == y,
    }
}

/// The concrete target an [`Inconsistency`] reports for a colliding pair --
/// whichever side actually names one (the more specific of the two), or
/// `None` if neither does. When one side is untargeted (`None`, "applies to
/// every asset") and the other names a specific asset, the genuine
/// collision is at that specific asset, not at "every asset", so the
/// `Some` side wins rather than the pair being reported as an
/// undifferentiated `None`.
fn colliding_target(a: &Option<String>, b: &Option<String>) -> Option<String> {
    a.clone().or_else(|| b.clone())
}

/// Within one rule's own top-level `constraints` -- descending into nested
/// `odrl:and`/`odrl:andSequence` (a conjunction: every child constraint
/// must hold at once, so two disagreeing `Eq` children genuinely are
/// unsatisfiable together), but **not** into `odrl:or`/`odrl:xone` (a
/// disjunction: two disagreeing `Eq` children are exactly the intended
/// "alternative, not a joint requirement" shape, not a contradiction) --
/// every pair of atomic (non-[`Constraint::is_logical`]), `Operator::Eq`
/// entries that share a `left_operand` but disagree on `right_operand`.
/// Nested `and`/`and_sequence` children are flattened into the same
/// same-rule comparison set as the rule's own top-level constraints, so a
/// contradiction split across nesting levels (one `Eq` at the rule's own
/// top level, its contradicting sibling one level inside an `and`) is
/// still caught. When a node sets more than one of `xone`/`or`/`and`/
/// `and_sequence` at once, only the one `engine::Constraint::evaluate`
/// itself would honour (its own `xone > or > and > and_sequence`
/// precedence) is consulted here, so this check never flags a combination
/// the engine would not actually evaluate as a conjunction.
fn unsatisfiable_constraints_in(slot: RuleSlot, constraints: &[Constraint]) -> Vec<Inconsistency> {
    let mut atomic_eq: Vec<&Constraint> = Vec::new();
    collect_conjunctive_atomic_eq(constraints, &mut atomic_eq);
    let mut out = Vec::new();
    for i in 0..atomic_eq.len() {
        for j in (i + 1)..atomic_eq.len() {
            let (a, b) = (atomic_eq[i], atomic_eq[j]);
            if a.left_operand == b.left_operand && a.right_operand != b.right_operand {
                out.push(Inconsistency::UnsatisfiableConstraint {
                    rule: slot,
                    left_operand: a.left_operand.clone(),
                    right_operands: (a.right_operand.clone(), b.right_operand.clone()),
                });
            }
        }
    }
    out
}

/// Flattens `constraints` into `out`: every atomic (non-logical)
/// `Operator::Eq` entry at this level, plus -- recursively -- every atomic
/// `Eq` entry reachable through a chain of `odrl:and`/`odrl:andSequence`
/// nesting (a conjunction joins its children with everything else in the
/// same comparison set). A node under `odrl:or`/`odrl:xone` (a
/// disjunction) contributes nothing: its children are alternatives, not a
/// joint requirement, so they are never compared against anything outside
/// their own `or`/`xone`. Precedence when a node sets more than one of the
/// four mirrors `engine::Constraint::evaluate`'s own `xone > or > and >
/// and_sequence` (see `constraint_from` in this same module for why): the
/// first one present, in that order, is the only one consulted.
fn collect_conjunctive_atomic_eq<'a>(constraints: &'a [Constraint], out: &mut Vec<&'a Constraint>) {
    for c in constraints {
        if c.xone.is_some() || c.or.is_some() {
            continue;
        } else if let Some(children) = c.and.as_ref() {
            collect_conjunctive_atomic_eq(children, out);
        } else if let Some(children) = c.and_sequence.as_ref() {
            collect_conjunctive_atomic_eq(children, out);
        } else if c.operator == Operator::Eq {
            out.push(c);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IngestError {
    Json(String),
    UnknownContext(String),
    MalformedContext(String),
    NotANodeObject,
    NoPolicyNode,
    SeveralPolicyNodes(Vec<String>),
    RuleWithoutAction(String),
    /// A rule stated as a bare `{"@id": …}` reference to a body defined in
    /// a document this adapter does not resolve. An error rather than a
    /// skip: silently dropping a prohibition is fail-open.
    RuleIsABareReference(String, String),
    ConstraintWithoutOperator,
    ConstraintWithoutLeftOperand,
    ConstraintWithoutRightOperand,
    UnsupportedOperator(String),
    /// A logical constraint tree nested past `engine::MAX_CONSTRAINT_DEPTH`
    /// — the same bound the evaluator itself stops recursing at.
    ConstraintNestedTooDeep(usize),
}

impl std::fmt::Display for IngestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for IngestError {}

impl From<JsonLdError> for IngestError {
    fn from(e: JsonLdError) -> Self {
        match e {
            JsonLdError::UnknownContext(url) => IngestError::UnknownContext(url),
            JsonLdError::MalformedContext(what) => IngestError::MalformedContext(what),
            JsonLdError::NotANodeObject => IngestError::NotANodeObject,
        }
    }
}

/// Ingests the ODRL policy carried by one DSP contract offer/agreement
/// document (or by a bare ODRL policy document) into `engine`'s Section 5.2
/// `WirePolicy`.
pub fn ingest_policy(json: &str) -> Result<Ingested, IngestError> {
    let doc: serde_json::Value =
        serde_json::from_str(json).map_err(|e| IngestError::Json(e.to_string()))?;
    ingest_policy_value(&doc)
}

/// `ingest_policy` for a caller that already parsed the document.
pub fn ingest_policy_value(doc: &serde_json::Value) -> Result<Ingested, IngestError> {
    let expansion = expand(doc)?;
    let mut warnings = expansion.warnings;
    let mut root = expansion.node;

    // N1 (paper §3.1): rewrite an inverse property (odrl:hasPolicy,
    // odrl:assigneeOf, odrl:assignerOf) into its forward-direction
    // counterpart -- see jsonld.rs's own doc comment on this function. Runs
    // before N5 so a hasPolicy-synthesized policy-level target is itself
    // subject to N5's own compound-rule expansion, exactly like a target
    // the document stated directly.
    internalize_inverse_properties(&mut root, &mut warnings);

    // Policy-level odrl:target pushdown, at the graph level -- see
    // push_down_policy_level_target's own doc comment for why this runs
    // here, before N5, rather than staying the read-time-only fallback it
    // used to be. Composes with the N1 pass just above: a hasPolicy
    // reference that internalized into a *multi-valued* policy-level
    // target is pushed down and expanded exactly like one the document
    // stated directly.
    push_down_policy_level_target(&mut root);

    // N5 (paper §3.1): split a rule naming several actions and/or targets
    // into one atomic rule per combination, before rules_from/action_from
    // ever see it -- see jsonld.rs's own doc comment on this function.
    expand_compound_rules(&mut root, &mut warnings);

    let mut found: Vec<&Node> = Vec::new();
    collect_policy_nodes(&root, 0, &mut found);
    let node = match found.as_slice() {
        [] => return Err(IngestError::NoPolicyNode),
        [one] => *one,
        several => {
            return Err(IngestError::SeveralPolicyNodes(
                several
                    .iter()
                    .map(|n| n.id.clone().unwrap_or_else(|| "<no @id>".to_string()))
                    .collect(),
            ))
        }
    };

    let policy = policy_from(node, &mut warnings)?;
    let inconsistencies = detect_inconsistencies(&policy);
    Ok(Ingested {
        policy,
        warnings,
        inconsistencies,
    })
}

/// A floor `config` for the ingested policy: every action its own rules
/// name, declared so `engine` does not answer `Decision::Error` for a
/// vocabulary gap (Section 4.4) before it ever evaluates a rule.
///
/// **Not a substitute for a real ODRL Profile.** It declares no
/// `odrl:includedIn` edge, because a contract policy declares no action
/// taxonomy — a permission for `transfer` ingested through here will *not*
/// cover a request for `sell`. A host that wants real coverage builds its
/// `config` with `profile-interpreter` from actual Profile documents and
/// uses this only as a fallback.
///
/// **Includes every nested duty/remedy/consequence action, not only each
/// rule's own.** Section 4.4's vocabulary check applies uniformly to a
/// duty's `action` too (`decision::grants`'s own "unrecognized action ...
/// in the duty at ..." error), so a permission's `odrl:duty` naming
/// `compensate` needs `compensate` declared exactly as `use` itself does —
/// otherwise ingesting a real duty would trade one silent-Allow bug for a
/// noisy `Decision::Error` on every offer that carries one.
pub fn minimal_config(
    policy: &WirePolicy,
    duty_mode: DutyMode,
    behaviour: Behaviour,
) -> RequestConfig {
    let mut actions: BTreeSet<String> = BTreeSet::new();
    for rule in policy
        .permissions
        .iter()
        .chain(&policy.prohibitions)
        .chain(&policy.obligations)
    {
        collect_actions(rule, &mut actions);
    }
    RequestConfig {
        type_: "odrl:Profile".to_string(),
        id: "urn:dsp-odrl-adapter:minimal-config".to_string(),
        actions: actions
            .into_iter()
            .map(|id| WireActionDecl {
                id,
                included_in: None,
            })
            .collect(),
        duty_mode,
        behaviour,
        // Party-role scoping stays off for an ingested DSP offer: the
        // adapter has no way to know which claim key the host's own
        // identity plumbing puts the caller's identifier under, and
        // guessing `sub` would silently switch on a decision-semantics
        // change the host never asked for. A host that wants it sets
        // `partyIdentityClaim` on the config this returns.
        party_identity_claim: None,
        // Same reasoning, same always-off default, for the newer and
        // equally host-deployment-shaped `agreementAssigneeClaim`. A host
        // that wants Agreement-assignee enforcement sets it on the config
        // this returns.
        agreement_assignee_claim: None,
    }
}

/// Inserts `rule`'s own action, then recurses into its `odrl:duty`,
/// `odrl:remedy`, and `odrl:consequence` — the three positions a `Rule`
/// can carry another `Rule` in. Terminates: `duty`/`remedy` are only ever
/// populated one level deep by this adapter (a nested duty carries no
/// `odrl:duty`/`odrl:remedy` of its own, per their Vocabulary domains —
/// see `duty_from`'s own `warn_wrong_domain` calls), and `consequence`'s
/// own chain is bounded at ingestion by `MAX_CONSEQUENCE_DEPTH`
/// (`consequence_from`), well short of anything requiring a depth guard
/// here as well.
fn collect_actions(rule: &Rule, actions: &mut BTreeSet<String>) {
    actions.insert(rule.action.clone());
    for duty in &rule.duty {
        collect_actions(duty, actions);
    }
    for remedy in &rule.remedy {
        collect_actions(remedy, actions);
    }
    if let Some(consequence) = &rule.consequence {
        collect_actions(consequence, actions);
    }
}

/// A complete Section 5.2 `Request` around one ingested policy, using
/// `minimal_config` above. `dataset_id` is the request's `odrl:target`, so
/// it is what each rule's own `odrl:target` is matched against.
pub fn request_for(
    policy: &WirePolicy,
    dataset_id: &str,
    action: &str,
    claims: Claims,
    duty_mode: DutyMode,
    behaviour: Behaviour,
) -> Request {
    Request {
        dataset_id: dataset_id.to_string(),
        action: action.to_string(),
        config: minimal_config(policy, duty_mode, behaviour),
        policies: vec![policy.clone()],
        claims,
        // This adapter resolves no `odrl:AssetCollection` membership of
        // its own — it has no state-of-the-world graph to resolve it
        // against — so this stays empty exactly as every other field this
        // ingestion path does not populate does.
        asset_collections: Vec::new(),
        context: None,
        party_collections: Vec::new(),
    }
}

// -- node walking ---------------------------------------------------------

/// Every node in the tree typed as an ODRL policy class. Depth-first from
/// the root, so a bare policy document finds itself, and a DSP negotiation
/// message finds the one nested under `dspace:offer`/`dspace:agreement` —
/// **matched by ODRL `@type`, not by the DSP property IRI**, which differs
/// between DSP 2024/1 (`https://w3id.org/dspace/2024/1/offer`) and 2025/1
/// (`…/2025/1/offer`) and would otherwise need one hardcoded case per DSP
/// revision.
fn collect_policy_nodes<'a>(node: &'a Node, depth: usize, out: &mut Vec<&'a Node>) {
    if depth > 8 {
        return;
    }
    if node.types.iter().any(|t| policy_kind(t).is_some()) {
        out.push(node);
        return;
    }
    for (_, values) in &node.props {
        for value in values {
            if let Expanded::Node(child) = value {
                collect_policy_nodes(child, depth + 1, out);
            }
        }
    }
}

/// Mutable counterpart of `collect_policy_nodes`, for the graph-rewrite
/// pass below that needs to modify the policy node's own rule properties
/// before N5 (`expand_compound_rules`) ever sees them.
fn collect_policy_nodes_mut<'a>(node: &'a mut Node, depth: usize, out: &mut Vec<&'a mut Node>) {
    if depth > 8 {
        return;
    }
    if node.types.iter().any(|t| policy_kind(t).is_some()) {
        out.push(node);
        return;
    }
    for (_, values) in node.props.iter_mut() {
        for value in values.iter_mut() {
            if let Expanded::Node(child) = value {
                collect_policy_nodes_mut(child, depth + 1, out);
            }
        }
    }
}

/// Policy-level `odrl:target` pushdown, at the graph level, run in
/// `ingest_policy_value` before N5 (`expand_compound_rules`) — so a policy
/// declaring **more than one** target correctly participates in N5's own
/// compound-rule expansion instead of being silently truncated to its
/// first value the way `policy_from`'s `first_string(node, "target")` used
/// to (confirmed audit finding: no length check, no warning, unlike the
/// sibling `policy_action_from`, which at least warns). For each of
/// `permission`/`prohibition`/`obligation` that does not already carry its
/// own `odrl:target`, every policy-level target value is copied onto it
/// verbatim (an IRI, a literal, or an inline node) — exactly the shape
/// `expand_one_rule` already knows how to cross-product, so a rule that
/// ends up with N>1 copied targets is expanded into N atomic rules by the
/// very next pass rather than truncated to one.
///
/// **Only `odrl:target` gets this graph-level treatment, not
/// `odrl:action`.** `policy_action_from`'s existing single-value-with-
/// warning fallback already composes correctly with N5 as it stands: a
/// rule with no action of its own contributes exactly one "no action"
/// variant to N5's cross product (`expand_one_rule`'s `action_variants:
/// vec![None]` case), which then falls through to that unchanged fallback
/// — so widening it here would only duplicate work N5 already does for
/// free, for a truncation this crate's own README already discloses.
///
/// A no-op unless the document resolves to exactly one policy node.
/// `ingest_policy_value` itself rejects zero or several policy nodes right
/// after this runs (`NoPolicyNode` / `SeveralPolicyNodes`), so silently
/// doing nothing here for those shapes is safe: there is no unambiguous
/// "the policy" to push a target down from.
pub(crate) fn push_down_policy_level_target(root: &mut Node) {
    let mut nodes: Vec<&mut Node> = Vec::new();
    collect_policy_nodes_mut(root, 0, &mut nodes);
    let [policy] = nodes.as_mut_slice() else {
        return;
    };
    let target_prop = format!("{ODRL_NS}target");
    let policy_targets = policy.get(&target_prop).to_vec();
    if policy_targets.is_empty() {
        return;
    }
    for local in ["permission", "prohibition", "obligation"] {
        let rule_prop = format!("{ODRL_NS}{local}");
        let Some((_, rules)) = policy.props.iter_mut().find(|(k, _)| k == &rule_prop) else {
            continue;
        };
        for rule in rules.iter_mut() {
            if let Expanded::Node(rule_node) = rule {
                if rule_node.get(&target_prop).is_empty() {
                    rule_node.push(target_prop.clone(), policy_targets.clone());
                }
            }
        }
    }
}

/// `Some(kind)` when `iri` names an ODRL policy class — the string that
/// becomes `WirePolicy::kind`. `odrl:Policy` maps to `Set`, ODRL's own
/// unrestricted subclass, since `kind` is a concrete label.
fn policy_kind(iri: &str) -> Option<String> {
    let local = iri.strip_prefix(ODRL_NS)?;
    if !POLICY_CLASSES.contains(&local) {
        return None;
    }
    Some(if local == "Policy" {
        "Set".to_string()
    } else {
        local.to_string()
    })
}

/// This adapter's compaction convention for a *vocabulary* IRI — see this
/// module's own doc comment. Never applied to a `rightOperand`.
pub(crate) fn compact(iri: &str) -> String {
    iri.strip_prefix(ODRL_NS).unwrap_or(iri).to_string()
}

fn odrl(node: &Node, local: &str) -> Vec<Expanded> {
    node.get(&format!("{ODRL_NS}{local}")).to_vec()
}

/// The string an expanded value carries, whichever form it took: an IRI, a
/// literal, or a node reference that is nothing but an `@id`.
pub(crate) fn as_string(value: &Expanded) -> Option<String> {
    match value {
        Expanded::Iri(iri) => Some(iri.clone()),
        Expanded::Literal(lit) => Some(lit.clone()),
        Expanded::Node(n) if n.props.is_empty() => n.id.clone(),
        Expanded::Node(_) => None,
    }
}

fn first_string(node: &Node, local: &str) -> Option<String> {
    odrl(node, local).first().and_then(as_string)
}

// -- policy ---------------------------------------------------------------

pub(crate) fn policy_from(
    node: &Node,
    warnings: &mut Vec<String>,
) -> Result<WirePolicy, IngestError> {
    let kind = node
        .types
        .iter()
        .find_map(|t| policy_kind(t))
        .expect("collect_policy_nodes only yields policy nodes");

    let id = node.id.clone().unwrap_or_else(|| {
        warnings
            .push("the policy node carries no @id; WirePolicy.id is the empty string".to_string());
        String::new()
    });
    let assigner = first_string(node, "assigner").unwrap_or_else(|| {
        warnings.push(
            "the policy names no odrl:assigner; WirePolicy.assigner is the empty string"
                .to_string(),
        );
        String::new()
    });

    // ODRL scopes a Policy-level odrl:target to every rule the policy
    // carries; `engine::Rule` has a per-rule target and no policy-level
    // one, so the faithful mapping is to push it down onto each rule that
    // does not name its own.
    let policy_target = first_string(node, "target");

    // Information Model §2.7.1 "Compact Policy": shared properties MAY
    // include "One or many `action` properties" declared once at the
    // Policy level, with the normative processing step "Replicate these
    // properties in the Rule" for every Rule lacking its own -- the exact
    // same shorthand `policy_target` above already implements for
    // `odrl:target`. Read with the same compaction convention `action_from`
    // applies to a rule's own `odrl:action` (an IRI or literal is stripped
    // of the ODRL namespace; an Action node's `rdf:value` is used, ignoring
    // any policy-level `odrl:refinement`, which a rule pushdown target
    // never carried either).
    let policy_action = policy_action_from(node, warnings);

    if !odrl(node, "profile").is_empty() {
        warnings.push(
            "the policy declares an odrl:profile; this adapter does not load it, so any term it \
             defines is ingested as an ordinary opaque string"
                .to_string(),
        );
    }
    // Information Model §2.9 puts no cardinality-of-one limit on
    // `odrl:inheritFrom` -- `WirePolicy.inherit_from` is itself an
    // `Option<Vec<String>>` for exactly that reason (`wire.rs`: "the `id`s
    // of zero or more parent policies"), and `engine::wire::resolve_one`
    // already folds every named parent's rules transitively, one
    // `parent_id` at a time, in the order `parent_ids` lists them. So every
    // value is read, in document order, not just the first.
    //
    // Each value is IRI-typed per the bundled JSON-LD context's
    // `"@type": "@id"` on this term -- the same convention `target` already
    // gets, not the vocabulary-compaction convention `action`/`leftOperand`
    // get -- so it is carried through exactly as written, never compacted.
    // The referenced parent need not resolve to anything *in this same
    // document*: `ingest_policy` ingests exactly one policy node per call,
    // so the IRI is carried through uninterpreted, and resolving it against
    // a request's full `policies` list is `engine::wire::resolve_inherit_from`'s
    // job, not this adapter's.
    //
    // An empty result (the term absent, or present with an empty array --
    // indistinguishable after expansion) stays `None` rather than
    // `Some(vec![])`, matching `WirePolicy.inherit_from`'s own "`None` ...
    // a policy with no parent" doc comment and keeping every document that
    // never uses this feature at all ingesting byte-for-byte as before.
    let inherit_from = {
        let parents: Vec<String> = odrl(node, "inheritFrom")
            .iter()
            .filter_map(as_string)
            .collect();
        if parents.is_empty() {
            None
        } else {
            Some(parents)
        }
    };

    // `engine::Policy` really evaluates `odrl:conflict` now (root README,
    // "Conflict strategy (`odrl:conflict`)"), and `WirePolicy::conflict`
    // mirrors it field for field -- so it is read with the same
    // vocabulary-compaction convention `action`/`leftOperand` already use
    // (`odrl:conflict` is `@type: @vocab` in the bundled context, unlike the
    // IRI-typed `odrl:inheritFrom` above), not carried through as an opaque
    // string. Absent, it stays `ConflictStrategy::default()` -- ODRL's own
    // `invalid`, unchanged from before this field was read at all.
    let conflict = match first_string(node, "conflict").map(|term| compact(&term)) {
        None => ConflictStrategy::default(),
        Some(term) => conflict_strategy_from(&term).unwrap_or_else(|| {
            // A term outside odrl's own perm/prohibit/invalid three is
            // *not* `IngestError`, unlike an unsupported `odrl:operator` or
            // an empty `odrl:and`/`odrl:andSequence`: those fail closed
            // because dropping them would leave a rule *less* constrained
            // (fail-open for a permission). Falling back to
            // `ConflictStrategy::default()` here does the opposite --
            // `invalid` voids a genuine conflict outright, which a
            // `Decision` never distinguishes from `prohibit`'s own
            // deny-overrides outcome, so no policy becomes *more*
            // permissive than it already was before this mapping existed.
            // So this is warned about, the same convention
            // `warn_wrong_domain` below already uses for a shape this
            // adapter cannot map without guessing.
            warnings.push(format!(
                "the policy declares \"odrl:conflict\": \"{term}\", which is not one of odrl's own \
                 perm/prohibit/invalid; the engine's own default applies instead (invalid: a policy \
                 whose permission and prohibition both match is void)"
            ));
            ConflictStrategy::default()
        }),
    };

    Ok(WirePolicy {
        id,
        kind,
        assigner,
        assignee: first_string(node, "assignee"),
        permissions: rules_from(
            node,
            "permission",
            policy_target.as_deref(),
            policy_action.as_deref(),
            warnings,
        )?,
        prohibitions: rules_from(
            node,
            "prohibition",
            policy_target.as_deref(),
            policy_action.as_deref(),
            warnings,
        )?,
        obligations: rules_from(
            node,
            "obligation",
            policy_target.as_deref(),
            policy_action.as_deref(),
            warnings,
        )?,
        conflict,
        inherit_from,
        profile: Vec::new(),
    })
}

/// This adapter's mapping for `odrl:conflict`'s three real terms onto
/// `engine::decision::ConflictStrategy` -- exactly the `odrl:ConflictTerm`
/// enumeration Information Model §2.10 defines, nothing invented. `None`
/// for anything else, including a real term this engine cannot evaluate
/// (there are none: all three are) and a profile-declared one
/// (`ex:assigneeWins`) -- see the caller for what happens then.
fn conflict_strategy_from(term: &str) -> Option<ConflictStrategy> {
    match term {
        "perm" => Some(ConflictStrategy::Perm),
        "prohibit" => Some(ConflictStrategy::Prohibit),
        "invalid" => Some(ConflictStrategy::Invalid),
        _ => None,
    }
}

fn rules_from(
    policy: &Node,
    local: &str,
    policy_target: Option<&str>,
    policy_action: Option<&str>,
    warnings: &mut Vec<String>,
) -> Result<Vec<Rule>, IngestError> {
    let mut rules = Vec::new();
    for value in odrl(policy, local) {
        let Expanded::Node(node) = value else {
            return Err(IngestError::RuleIsABareReference(
                local.to_string(),
                as_string(&value).unwrap_or_default(),
            ));
        };
        rules.push(rule_from(
            &node,
            local,
            policy_target,
            policy_action,
            warnings,
        )?);
    }
    Ok(rules)
}

fn rule_from(
    node: &Node,
    local: &str,
    policy_target: Option<&str>,
    policy_action: Option<&str>,
    warnings: &mut Vec<String>,
) -> Result<Rule, IngestError> {
    let (action, action_refinement) = action_from(node, local, policy_action, warnings)?;

    let mut constraints = Vec::new();
    for value in odrl(node, "constraint") {
        constraints.push(constraint_from(&value, 0)?);
    }

    let target = first_string(node, "target").or_else(|| policy_target.map(str::to_string));
    let mut rule = Rule {
        target,
        action_refinement,
        ..Rule::new(action, constraints)
    };

    // `odrl:duty` (Vocabulary: domain Permission, also read at Policy
    // level per the Information Model) gates *this* permission: it "must
    // be satisfied for the Permission to be exercised". Only a permission
    // reads it here; `Policy::obligations` is where the Policy-level
    // reading already lands, one rule per declared `odrl:obligation`, so
    // there is no second place in this per-rule function that means that.
    if local == "permission" {
        rule.duty = duties_from(node, "duty", warnings)?;
    } else {
        warn_wrong_domain(node, "duty", local, "Permission", warnings);
    }

    // `odrl:remedy` (Vocabulary: domain Prohibition) — Model §2.6.7's
    // Duty that "MUST be fulfilled in case that a Prohibition has been
    // infringed". Never lifts the prohibition itself; `engine` already
    // encodes that.
    if local == "prohibition" {
        rule.remedy = duties_from(node, "remedy", warnings)?;
    } else {
        warn_wrong_domain(node, "remedy", local, "Prohibition", warnings);
    }

    // `odrl:consequence` (Vocabulary: domain Duty) — an `odrl:obligation`
    // rule *is itself* the Policy-level Duty (there is no separate nested
    // "duty" property to unwrap for it, unlike a permission's `odrl:duty`
    // above), so its own `odrl:consequence` is read right here, the same
    // way a nested duty's is in `duty_from` below.
    if local == "obligation" {
        rule.consequence = consequence_from(node, 0, warnings)?;
    } else {
        warn_wrong_domain(node, "consequence", local, "Duty", warnings);
    }

    warn_unevaluated_rule_properties(node, local, warnings);

    Ok(rule)
}

/// Reads every nested Duty under `odrl:{property}` (`"duty"` on a
/// permission, `"remedy"` on a prohibition) into the `Rule`s
/// `engine::Rule::duty`/`::remedy` hold directly — each one built the same
/// way a top-level rule is (action, constraints, own optional target),
/// plus its own `odrl:consequence` chain, since a Duty's domain includes
/// that property too.
fn duties_from(
    node: &Node,
    property: &str,
    warnings: &mut Vec<String>,
) -> Result<Vec<Rule>, IngestError> {
    let mut duties = Vec::new();
    for value in odrl(node, property) {
        let Expanded::Node(child) = value else {
            // A bare `{"@id": …}` reference to a duty defined elsewhere:
            // silently dropping it would leave the permission it was meant
            // to gate unconditional, or the prohibition's remedy
            // unenforced — the same fail-open `rules_from` above already
            // refuses for a top-level rule.
            return Err(IngestError::RuleIsABareReference(
                property.to_string(),
                as_string(&value).unwrap_or_default(),
            ));
        };
        // A permission's `odrl:duty` or a prohibition's `odrl:remedy` is a
        // fresh duty chain, not a continuation of some enclosing
        // `odrl:consequence` walk, so it starts its own depth count at 0 —
        // exactly as `engine::decision::outstanding_duty` starts the same
        // duty at depth 0 (see its own doc comment).
        duties.push(duty_from(&child, property, 0, warnings)?);
    }
    Ok(duties)
}

/// One Duty node reached in duty position (a permission's `odrl:duty`, a
/// prohibition's `odrl:remedy`, or an `odrl:consequence` successor) —
/// action, constraints, an optional own target (not inherited from the
/// policy: a duty's target, when it states one, is the duty's own
/// deliverable, not the asset the permission/prohibition it hangs off is
/// about), and its own `odrl:consequence`, if any.
///
/// `depth` is *this* duty's own position in a consequence chain (0 for a
/// permission's `odrl:duty` / a prohibition's `odrl:remedy`, or whatever
/// depth [`consequence_from`] reached to build this node as a successor);
/// it is what gets offered to this duty's own `odrl:consequence` lookup
/// below, one hop deeper, mirroring
/// `engine::decision::outstanding_duty_at`'s own `depth + 1` recursion.
fn duty_from(
    node: &Node,
    local: &str,
    depth: usize,
    warnings: &mut Vec<String>,
) -> Result<Rule, IngestError> {
    // A Duty node never inherits the enclosing Policy's `odrl:action` --
    // exactly like a Duty's own `target` above, which is never inherited
    // from the policy either (see this function's own doc comment): the
    // §2.7.1 Compact Policy pushdown replicates onto "the Rule" the Policy
    // itself carries (permission/prohibition/obligation), not onto a nested
    // duty/remedy/consequence reached through one of those.
    let (action, action_refinement) = action_from(node, local, None, warnings)?;

    let mut constraints = Vec::new();
    for value in odrl(node, "constraint") {
        constraints.push(constraint_from(&value, 0)?);
    }

    let mut rule = Rule {
        target: first_string(node, "target"),
        action_refinement,
        ..Rule::new(action, constraints)
    };
    rule.consequence = consequence_from(node, depth + 1, warnings)?;

    // A Duty's own domain carries neither `odrl:duty` (Permission's) nor
    // `odrl:remedy` (Prohibition's); either appearing here is an
    // unmappable shape, not silently droppable — dropping a duty's own
    // gating condition would be exactly the fail-open direction this item
    // exists to close.
    warn_wrong_domain(node, "duty", local, "Permission", warnings);
    warn_wrong_domain(node, "remedy", local, "Prohibition", warnings);

    warn_unevaluated_rule_properties(node, local, warnings);

    Ok(rule)
}

/// `odrl:consequence` on a Duty node (Vocabulary: domain Duty) — "the
/// consequent Duty" `engine::Rule::consequence` chains to. Bounded at
/// [`MAX_CONSEQUENCE_DEPTH`], the same bound the engine itself stops
/// walking a chain at, so a chain deeper than that is dropped (warned,
/// never silently) rather than built into a `Rule` the engine would never
/// fully evaluate anyway.
fn consequence_from(
    node: &Node,
    depth: usize,
    warnings: &mut Vec<String>,
) -> Result<Option<Box<Rule>>, IngestError> {
    let values = odrl(node, "consequence");
    let Some(first) = values.first() else {
        return Ok(None);
    };
    if values.len() > 1 {
        warnings.push(format!(
            "this odrl:consequence carries {} duties; engine::Rule::consequence models a single \
             successor per duty (see its own doc comment on why), so only the first is ingested",
            values.len()
        ));
    }
    if depth >= MAX_CONSEQUENCE_DEPTH {
        warnings.push(format!(
            "an odrl:consequence chain nested past MAX_CONSEQUENCE_DEPTH ({MAX_CONSEQUENCE_DEPTH}) \
             is dropped rather than ingested past the depth the engine's own outstanding_duty \
             would ever walk"
        ));
        return Ok(None);
    }
    let Expanded::Node(child) = first else {
        return Err(IngestError::RuleIsABareReference(
            "consequence".to_string(),
            as_string(first).unwrap_or_default(),
        ));
    };
    // `child` is the successor duty this call was asked to build at `depth`
    // (the check just above already refused to build it past the bound);
    // `duty_from` uses that same `depth` to place *its own* consequence one
    // hop deeper.
    Ok(Some(Box::new(duty_from(
        child,
        "consequence",
        depth,
        warnings,
    )?)))
}

/// Properties a Rule may carry that `engine::Rule` has no field for and that
/// therefore never affect the decision: named in a warning rather than
/// dropped silently. `odrl:assignee`/`odrl:assigner` are the ones that
/// matter most -- a rule-level party scope that is lost widens who the rule
/// applies to (policy-level ones *are* ingested, into `WirePolicy`).
const UNEVALUATED_RULE_PROPERTIES: &[(&str, &str)] = &[
    ("output", "the asset its action produces"),
    ("assignee", "the rule's assignee"),
    ("assigner", "the rule's assigner"),
    ("relation", "the asset relation its target is restricted by"),
    ("compensatedParty", "a party role"),
    ("informedParty", "a party role"),
    ("attributedParty", "a party role"),
    ("consentingParty", "a party role"),
    ("trackingParty", "a party role"),
    ("function", "a party function"),
];

fn warn_unevaluated_rule_properties(node: &Node, local: &str, warnings: &mut Vec<String>) {
    for (property, meaning) in UNEVALUATED_RULE_PROPERTIES {
        if !odrl(node, property).is_empty() {
            let warning = format!(
                "the odrl:{local} rule carries odrl:{property} ({meaning}); engine::Rule has no \
                 field for it, so it is dropped, not evaluated"
            );
            // A compound rule is copied per atomic rule before this runs;
            // name the property once, not once per copy.
            if !warnings.contains(&warning) {
                warnings.push(warning);
            }
        }
    }
}

/// Warns when `node` (a rule of kind `local`) carries `odrl:{property}`,
/// whose Vocabulary domain is `expected_domain`, not `local` — a shape
/// this adapter cannot map without guessing which `Rule` field the author
/// actually meant, so it is named and dropped rather than silently
/// ignored or misfiled.
fn warn_wrong_domain(
    node: &Node,
    property: &str,
    local: &str,
    expected_domain: &str,
    warnings: &mut Vec<String>,
) {
    if !odrl(node, property).is_empty() {
        warnings.push(format!(
            "the odrl:{local} rule carries odrl:{property}, whose domain is odrl:{expected_domain}, \
             not odrl:{local}; dropped rather than mapped to the wrong engine::Rule field"
        ));
    }
}

/// Reads the Policy-level `odrl:action` a Compact Policy (Information Model
/// §2.7.1) may declare once for the whole policy, for `policy_from` to offer
/// to [`action_from`] as the fallback a Rule naming none of its own falls
/// back to -- the same role `policy_target` plays for `odrl:target` above.
/// Applies this adapter's ordinary vocabulary-term compaction to whichever
/// of the two `odrl:action` shapes is present (a plain term, or an Action
/// node's `rdf:value`); a policy-level `odrl:refinement` is not read here,
/// matching the target pushdown, which likewise carries no per-rule detail
/// of its own.
fn policy_action_from(node: &Node, warnings: &mut Vec<String>) -> Option<String> {
    let values = odrl(node, "action");
    if values.len() > 1 {
        warnings.push(format!(
            "the policy names {} actions at its own level; this adapter's odrl:action pushdown \
             offers one default to a rule naming none of its own, so only the first is offered",
            values.len()
        ));
    }
    match values.first()? {
        Expanded::Iri(iri) => Some(compact(iri)),
        Expanded::Literal(lit) => Some(compact(lit)),
        Expanded::Node(action) => action
            .get(RDF_VALUE)
            .first()
            .and_then(as_string)
            .or_else(|| action.id.clone())
            .map(|s| compact(&s)),
    }
}

/// Reads a rule's `odrl:action`, in either of the two shapes ODRL 2.2
/// allows: the plain action term, or an Action node carrying `rdf:value`
/// plus one or more `odrl:refinement`s (the Information Model's own "print,
/// at most 2 copies" shape, which `engine::Rule::action_refinement` models
/// directly). When the rule names none of its own, falls back to
/// `policy_action` -- the Information Model §2.7.1 Compact Policy pushdown,
/// mirroring `policy_target`'s existing fallback for `odrl:target`.
fn action_from(
    node: &Node,
    local: &str,
    policy_action: Option<&str>,
    warnings: &mut Vec<String>,
) -> Result<(String, Option<Constraint>), IngestError> {
    let values = odrl(node, "action");
    if values.len() > 1 {
        warnings.push(format!(
            "the odrl:{local} rule names {} actions; this contract carries one action per rule, so \
             only the first is ingested",
            values.len()
        ));
    }
    let Some(value) = values.first() else {
        return policy_action
            .map(|action| (action.to_string(), None))
            .ok_or_else(|| IngestError::RuleWithoutAction(local.to_string()));
    };

    match value {
        Expanded::Iri(iri) => Ok((compact(iri), None)),
        Expanded::Literal(lit) => Ok((compact(lit), None)),
        Expanded::Node(action) => {
            let named = action
                .get(RDF_VALUE)
                .first()
                .and_then(as_string)
                .or_else(|| action.id.clone())
                .ok_or_else(|| IngestError::RuleWithoutAction(local.to_string()))?;

            let refinements: Vec<Constraint> = odrl(action, "refinement")
                .iter()
                .map(|r| constraint_from(r, 0))
                .collect::<Result<_, _>>()?;
            // Several refinements on one action are an implicit conjunction
            // (ODRL 2.2 §2.5); `engine::Rule` holds exactly one, and
            // `Constraint` is the type that already expresses "all of
            // these" natively.
            let refinement = match refinements.len() {
                0 => None,
                1 => refinements.into_iter().next(),
                _ => Some(Constraint::and(refinements)),
            };
            Ok((compact(&named), refinement))
        }
    }
}

// -- constraints ----------------------------------------------------------

fn constraint_from(value: &Expanded, depth: usize) -> Result<Constraint, IngestError> {
    let Expanded::Node(node) = value else {
        // A constraint given as a bare IRI reference is a pointer to a
        // constraint defined elsewhere in a document this adapter does not
        // resolve. Treating it as absent would silently widen a permission.
        return Err(IngestError::ConstraintWithoutOperator);
    };
    if depth > MAX_CONSTRAINT_DEPTH {
        // The same bound `engine::Constraint::evaluate` stops at: a tree
        // deeper than this could never change a decision anyway, and
        // building it would only grow the evaluator's stack.
        return Err(IngestError::ConstraintNestedTooDeep(depth));
    }

    // `xone`, then `or`, then `and`, then `and_sequence` — **the same fixed
    // precedence `engine::Constraint::evaluate` applies** when a
    // hand-written object sets more than one of them (see `Constraint`'s
    // own doc comment). Choosing a different order here would make an
    // ingested policy decide differently from the identical policy written
    // straight into Section 5.2 JSON, for exactly the input the engine
    // documents a rule for. `andSequence` is listed last so it stays behind
    // the other three exactly as `engine::Constraint::evaluate` does; it
    // does not change `.all()` semantics from `and` (see `and_sequence`'s
    // own doc comment in engine/src/constraint.rs), only the order its
    // children are read back in once ingested.
    for (local, build) in [
        (
            "xone",
            Constraint::xone as fn(Vec<Constraint>) -> Constraint,
        ),
        ("or", Constraint::or),
        ("and", Constraint::and),
        ("andSequence", Constraint::and_sequence),
    ] {
        // An `"odrl:and": []` is indistinguishable from an absent one after
        // expansion (an empty array contributes no values), so it falls
        // through to the atomic path below and surfaces as
        // `ConstraintWithoutLeftOperand` — still an error, which is the
        // part that matters: an empty `odrl:and` (or `odrl:andSequence`) is
        // *vacuously satisfied* in this engine, so accepting one would
        // silently make a permission unconditional.
        let children = odrl(node, local);
        if children.is_empty() {
            continue;
        }
        let mapped: Vec<Constraint> = children
            .iter()
            .map(|c| constraint_from(c, depth + 1))
            .collect::<Result<_, _>>()?;
        return Ok(build(mapped));
    }

    let left =
        first_string(node, "leftOperand").ok_or(IngestError::ConstraintWithoutLeftOperand)?;
    let operator_iri =
        first_string(node, "operator").ok_or(IngestError::ConstraintWithoutOperator)?;
    let operator = operator_from(&operator_iri)?;

    let right_values = odrl(node, "rightOperand");
    if right_values.is_empty() {
        return Err(IngestError::ConstraintWithoutRightOperand);
    }
    // A multi-valued ODRL rightOperand (what `isAnyOf` and friends really
    // take) becomes this engine's own comma-delimited string, which is the
    // convention `engine::Operator` already documents — including its lack
    // of any escaping convention for a value that itself contains a comma.
    let right: Vec<String> = right_values.iter().filter_map(as_string).collect();
    if right.is_empty() {
        return Err(IngestError::ConstraintWithoutRightOperand);
    }

    Ok(Constraint::new(compact(&left), operator, right.join(",")))
}

pub(crate) fn operator_from(iri: &str) -> Result<Operator, IngestError> {
    match iri.strip_prefix(ODRL_NS).unwrap_or(iri) {
        "eq" => Ok(Operator::Eq),
        "neq" => Ok(Operator::Neq),
        "lt" => Ok(Operator::Lt),
        "lteq" => Ok(Operator::Lteq),
        "gt" => Ok(Operator::Gt),
        "gteq" => Ok(Operator::Gteq),
        "isAnyOf" => Ok(Operator::IsAnyOf),
        "isAllOf" => Ok(Operator::IsAllOf),
        "isNoneOf" => Ok(Operator::IsNoneOf),
        "isPartOf" => Ok(Operator::IsPartOf),
        // Real ODRL 2.2 operators this engine has no evaluation for
        // (`odrl:isA`, `odrl:hasPart`), and anything a profile invented.
        // Dropping the constraint would leave the rule unconditional,
        // which for a permission is fail-open, so the ingest fails instead.
        _ => Err(IngestError::UnsupportedOperator(iri.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine::wire::{evaluate_request, WireDecision};

    const DSP_2024_1: &str = include_str!("../examples/dsp-2024-1-contract-request.jsonld");
    const DSP_2025_1: &str = include_str!("../examples/dsp-2025-1-contract-request.jsonld");
    /// A real Data Appeal Company EDC-originated ODRL offer (already
    /// unwrapped from its `PolicyDefinitionDto` envelope), mirrored here
    /// byte-for-byte from `/tmp/tdac-policy/normalized.json` so the N5
    /// regression test below does not depend on a path outside this repo.
    /// See `docs/spikes/2026-09-24-odrl-policy-validation-atomization-gap-analysis.md`
    /// in the `dataspace` repo for how this fixture was first found to
    /// reproduce the truncation gap.
    const TDAC_NORMALIZED: &str = include_str!("../examples/tdac-api-terms-normalized.json");

    /// The offer's own `odrl:target`, which ODRL scopes to the whole policy
    /// and this adapter therefore pushes down onto every rule that names
    /// none of its own (`engine::Rule` has a per-rule target and no
    /// policy-level one).
    const OFFER_TARGET: &str = "urn:uuid:3dd1add8-4d2d-569e-d634-8394a8836a88";
    const PROHIBITION_TARGET: &str = "urn:uuid:0f2b6dcb-5f0c-4d1e-9a5f-1c0e6f5f0aa1";

    /// Exactly the `engine::wire::WirePolicy` both fixture documents must
    /// ingest to — written out field for field rather than asserted
    /// piecemeal, so a mapping change anywhere shows up as a diff here.
    fn expected_policy() -> WirePolicy {
        WirePolicy {
            id: "urn:uuid:d526561f-528e-4d5a-ae12-9a9dd9b7a815".to_string(),
            kind: "Offer".to_string(),
            assigner: "urn:tsdshhs636378".to_string(),
            assignee: Some("urn:jashd766".to_string()),
            permissions: vec![
                Rule::targeting(
                    "use",
                    OFFER_TARGET,
                    vec![Constraint::and(vec![
                        Constraint::new("dateTime", Operator::Lteq, "2026-12-31T06:00:00Z"),
                        Constraint::new("purpose", Operator::Eq, "odrl:internal-use-only"),
                    ])],
                ),
                Rule {
                    target: Some(OFFER_TARGET.to_string()),
                    ..Rule::refined(
                        "print",
                        vec![],
                        Constraint::new("resolution", Operator::Lteq, "1200"),
                    )
                },
            ],
            prohibitions: vec![Rule::targeting(
                "distribute",
                PROHIBITION_TARGET,
                vec![Constraint::new(
                    "https://example.org/claims/region",
                    Operator::IsAnyOf,
                    "US,CN",
                )],
            )],
            obligations: vec![Rule::targeting("inform", OFFER_TARGET, vec![])],
            // Neither fixture declares `odrl:conflict`, and this adapter
            // would not ingest one if it did: ODRL's own default.
            conflict: ConflictStrategy::default(),
            // Neither fixture declares `odrl:inheritFrom` either, and this
            // adapter would not map it if it did -- see the warning in
            // `policy_from`.
            inherit_from: None,
            profile: Vec::new(),
        }
    }

    #[test]
    fn a_dsp_2024_1_contract_request_ingests_field_for_field_into_the_wire_policy() {
        let ingested = ingest_policy(DSP_2024_1).expect("the 2024/1 fixture must ingest");
        assert_eq!(ingested.policy, expected_policy());
    }

    #[test]
    fn the_same_policy_in_the_dsp_2025_1_bare_term_shape_ingests_to_an_identical_wire_policy() {
        // The headline property, and the reason this adapter expands
        // against the document's declared @context instead of stripping a
        // literal `odrl:` prefix off every key: the two fixtures share not
        // one property key spelling (`odrl:permission` vs `permission`,
        // `odrl:leftOperand` vs `leftOperand`) and must still produce one
        // identical policy. A prefix-stripper produces nothing at all from
        // the 2025/1 document, whose keys carry no prefix to strip.
        let ingested = ingest_policy(DSP_2025_1).expect("the 2025/1 fixture must ingest");
        assert_eq!(ingested.policy, expected_policy());
    }

    #[test]
    fn a_right_operand_literal_that_starts_with_odrl_is_kept_verbatim() {
        // The exact input Prometheus-X odrl-manager's
        // `policy-helper/idsa.parser.json.ts` corrupts: it recursively
        // strips the literal string "odrl:" from every key *and every
        // string value*, so this right operand would arrive as
        // "internal-use-only" and silently compare unequal to the claim the
        // provider actually wrote. Nothing here strips anything from a
        // value: `odrl:rightOperand` carries no `@type` coercion in any of
        // the four bundled contexts, so its value is a plain literal and a
        // plain literal is taken exactly as written.
        for (label, fixture) in [("2024/1", DSP_2024_1), ("2025/1", DSP_2025_1)] {
            let ingested = ingest_policy(fixture).expect("fixture must ingest");
            let Some(children) = ingested.policy.permissions[0].constraints[0].and.as_ref() else {
                panic!("{label}: permission[0]'s constraint must be an odrl:and group");
            };
            assert_eq!(
                children[1].right_operand, "odrl:internal-use-only",
                "{label}: a right-operand literal beginning with `odrl:` must survive verbatim"
            );
        }
    }

    #[test]
    fn a_bare_odrl_policy_document_with_no_dsp_envelope_ingests_too() {
        // A host that has already unwrapped the negotiation message hands
        // the policy object itself; the policy node is found by its ODRL
        // `@type`, not by a hardcoded `dspace:offer` property IRI (which
        // differs between DSP 2024/1 and 2025/1 anyway).
        let doc = r#"{
          "@context": "http://www.w3.org/ns/odrl.jsonld",
          "@type": "Offer",
          "@id": "urn:uuid:bare-offer",
          "assigner": "did:web:provider.example",
          "target": "urn:asset:A",
          "permission": [{ "action": "use" }]
        }"#;
        let ingested = ingest_policy(doc).expect("a bare ODRL offer must ingest");
        assert_eq!(ingested.policy.id, "urn:uuid:bare-offer");
        assert_eq!(ingested.policy.kind, "Offer");
        assert_eq!(ingested.policy.assignee, None);
        assert_eq!(
            ingested.policy.permissions,
            vec![Rule::targeting("use", "urn:asset:A", vec![])]
        );
    }

    #[test]
    fn a_prohibition_keyed_by_its_full_odrl_iri_instead_of_the_compact_term_still_ingests() {
        // `http://www.w3.org/ns/odrl.jsonld` maps `prohibition` 1:1 onto
        // `http://www.w3.org/ns/odrl/2/prohibition`; writing that absolute
        // IRI directly in place of the compact term is legal,
        // RDF-equivalent JSON-LD, not a malformed document. Before the
        // `expand_iri` fix this key expanded to nothing and was dropped
        // with zero warning, so the whole prohibition vanished -- the
        // fail-open direction this crate's README calls "the worst answer
        // available".
        let doc = r#"{
          "@context": "http://www.w3.org/ns/odrl.jsonld",
          "@type": "Offer",
          "@id": "urn:uuid:t",
          "assigner": "did:web:provider.example",
          "target": "urn:asset:A",
          "permission": [{ "action": "use" }],
          "http://www.w3.org/ns/odrl/2/prohibition": [{ "action": "distribute" }]
        }"#;
        let ingested = ingest_policy(doc).expect("a full-IRI-keyed prohibition must still ingest");
        assert_eq!(
            ingested.policy.prohibitions,
            vec![Rule::targeting("distribute", "urn:asset:A", vec![])],
            "warnings: {:?}",
            ingested.warnings
        );
        assert!(
            ingested.warnings.is_empty(),
            "warnings: {:?}",
            ingested.warnings
        );
    }

    #[test]
    fn an_unrecognized_odrl_conflict_value_is_warned_about_and_falls_back_to_the_engines_own_default(
    ) {
        // This test used to be
        // `a_declared_odrl_conflict_term_is_warned_about_rather_than_silently_dropped`,
        // documenting that *no* `odrl:conflict` value was ever ingested --
        // not even a real, recognized `"perm"`. Now that `policy_from`
        // actually maps the three real terms (see
        // `a_declared_odrl_conflict_value_ingests_into_wire_policys_conflict_field`
        // above), that premise is false for `"perm"` specifically, so this
        // test is repointed at the one case where a warning-and-fallback is
        // still the right answer: a `conflict` value that is not one of
        // odrl's own perm/prohibit/invalid three (`ex:assigneeWins`, say --
        // a profile-declared strategy this engine has no way to run). This
        // adapter cannot guess what an unrecognized strategy should do, so
        // it warns and falls back to `ConflictStrategy::default()`, exactly
        // the "wrong-domain" convention `warn_wrong_domain` already uses --
        // rather than an `IngestError`, because unlike dropping a
        // constraint or a rule, falling back to `invalid` here never makes
        // the policy *more* permissive than it already was.
        let doc = r#"{
          "@context": "http://www.w3.org/ns/odrl.jsonld",
          "@type": "Offer",
          "@id": "urn:uuid:conflicting-offer",
          "assigner": "did:web:provider.example",
          "target": "urn:asset:A",
          "conflict": "ex:assigneeWins",
          "permission": [{ "action": "use" }],
          "prohibition": [{ "action": "use" }]
        }"#;
        let ingested = ingest_policy(doc)
            .expect("a policy declaring an unrecognized odrl:conflict still ingests");
        assert_eq!(
            ingested.policy.conflict,
            ConflictStrategy::default(),
            "an unrecognized strategy falls back to the engine's own default rather than being invented"
        );
        assert!(
            ingested
                .warnings
                .iter()
                .any(|w| w.contains("odrl:conflict")),
            "warnings: {:?}",
            ingested.warnings
        );

        // The control: an otherwise identical offer that declares no
        // conflict term warns about nothing of the sort, so the assertion
        // above is about the unrecognized declaration and not about a
        // warning this adapter emits for every policy.
        let quiet = ingest_policy(&doc.replace("\"conflict\": \"ex:assigneeWins\",", ""))
            .expect("must ingest");
        assert!(
            !quiet.warnings.iter().any(|w| w.contains("odrl:conflict")),
            "warnings: {:?}",
            quiet.warnings
        );
    }

    #[test]
    fn an_unknown_context_url_is_a_named_error_not_a_silently_empty_policy() {
        // This adapter never fetches a context over the network, so an
        // unbundled one cannot be resolved. Ignoring it would leave every
        // term unexpandable and yield an empty policy — which for a
        // document whose prohibitions all vanished is fail-open.
        let doc = r#"{
          "@context": "https://example.org/some/other/context.jsonld",
          "@type": "odrl:Offer",
          "odrl:permission": [{ "odrl:action": "odrl:use" }]
        }"#;
        assert_eq!(
            ingest_policy(doc),
            Err(IngestError::UnknownContext(
                "https://example.org/some/other/context.jsonld".to_string()
            ))
        );
    }

    #[test]
    fn a_constraint_written_with_the_idsa_examples_odrl_operand_misspelling_is_a_named_error() {
        // The IDSA specification's own contract-request-message.json
        // example writes `odrl:operand`; ODRL 2.2 names the property
        // `odrl:operator`. Quietly accepting the misspelling would make
        // this adapter's behaviour depend on a typo rather than on the
        // vocabulary, so a constraint with no `odrl:operator` is rejected
        // by name.
        let doc = r#"{
          "@context": "https://w3id.org/dspace/2024/1/context.json",
          "@type": "odrl:Offer",
          "odrl:permission": [{
            "odrl:action": "odrl:use",
            "odrl:constraint": [{
              "odrl:leftOperand": "odrl:dateTime",
              "odrl:operand": "odrl:lteq",
              "odrl:rightOperand": { "@value": "2023-12-31T06:00Z", "@type": "xsd:dateTime" }
            }]
          }]
        }"#;
        assert_eq!(
            ingest_policy(doc),
            Err(IngestError::ConstraintWithoutOperator)
        );
    }

    #[test]
    fn an_operator_outside_this_engines_ten_is_a_named_error_not_a_dropped_constraint() {
        // `odrl:hasPart` is real ODRL 2.2 and this engine has no operator
        // for it. Dropping the constraint would leave a permission granted
        // unconditionally — the fail-open direction — so the whole ingest
        // fails, citing the operator IRI.
        let doc = r#"{
          "@context": "https://w3id.org/dspace/2024/1/context.json",
          "@type": "odrl:Offer",
          "odrl:permission": [{
            "odrl:action": "odrl:use",
            "odrl:constraint": [{
              "odrl:leftOperand": "odrl:spatial",
              "odrl:operator": "odrl:hasPart",
              "odrl:rightOperand": "EU"
            }]
          }]
        }"#;
        assert_eq!(
            ingest_policy(doc),
            Err(IngestError::UnsupportedOperator(
                "http://www.w3.org/ns/odrl/2/hasPart".to_string()
            ))
        );
    }

    #[test]
    fn a_constraint_setting_several_logical_keys_resolves_by_the_engines_own_precedence() {
        // A hand-written document *can* set more than one of
        // `odrl:and`/`odrl:or`/`odrl:xone` on one constraint node, and
        // `engine::Constraint::evaluate` resolves that by a fixed
        // `xone > or > and` precedence (constraint.rs's own doc comment).
        // This adapter has to pick the same one, or an ingested policy
        // would decide differently from the identical policy written
        // straight into Section 5.2 JSON.
        let doc = r#"{
          "@context": "https://w3id.org/dspace/2024/1/context.json",
          "@type": "odrl:Offer",
          "odrl:permission": [{
            "odrl:action": "odrl:use",
            "odrl:constraint": [{
              "odrl:and": [
                { "odrl:leftOperand": "odrl:purpose", "odrl:operator": "odrl:eq", "odrl:rightOperand": "a" }
              ],
              "odrl:xone": [
                { "odrl:leftOperand": "odrl:purpose", "odrl:operator": "odrl:eq", "odrl:rightOperand": "b" }
              ]
            }]
          }]
        }"#;
        let ingested = ingest_policy(doc).expect("must ingest");
        let constraint = &ingested.policy.permissions[0].constraints[0];
        assert!(
            constraint.and.is_none(),
            "`odrl:and` must lose to `odrl:xone`, as it does in the engine"
        );
        assert_eq!(
            constraint.xone.as_ref().map(|c| c[0].right_operand.clone()),
            Some("b".to_string())
        );
    }

    #[test]
    fn an_and_sequence_constraint_ingests_its_children_in_document_order() {
        // README.md's own compatibility table ("not mapped" row for
        // `odrl:andSequence`) documents this exact gap: `engine::Constraint`
        // has carried `and_sequence` (the same `.all()` semantics as
        // `odrl:and` — see that field's own doc comment in
        // engine/src/constraint.rs) since before this adapter's precedence
        // loop was written, but `constraint_from`'s loop over the logical
        // keys still only recognizes `xone`/`or`/`and`. A real document's
        // `odrl:andSequence` therefore falls through to the atomic
        // `leftOperand`/`operator`/`rightOperand` path below it, finds none
        // of the three (the two children live under `odrl:andSequence`, not
        // at this node), and fails closed with `ConstraintWithoutLeftOperand`
        // — silently *rejecting* the permission rather than silently
        // widening it, which is why this is a real ingestion gap and not a
        // correctness bug in the fail-open sense, but a gap all the same for
        // a construct `engine` already evaluates once populated.
        //
        // Two `dateTime` bounds, deliberately in the order a "not before X,
        // not after Y" window would actually be written, so a fix that
        // silently reversed them (or built `and` instead of `and_sequence`)
        // would still fail this test even though both misencodings evaluate
        // identically for every claims map this engine could ever see.
        let doc = r#"{
          "@context": "https://w3id.org/dspace/2024/1/context.json",
          "@type": "odrl:Offer",
          "odrl:permission": [{
            "odrl:action": "odrl:use",
            "odrl:constraint": [{
              "odrl:andSequence": [
                {
                  "odrl:leftOperand": "odrl:dateTime",
                  "odrl:operator": "odrl:gteq",
                  "odrl:rightOperand": { "@value": "2026-01-01T00:00:00Z", "@type": "xsd:dateTime" }
                },
                {
                  "odrl:leftOperand": "odrl:dateTime",
                  "odrl:operator": "odrl:lteq",
                  "odrl:rightOperand": { "@value": "2026-12-31T06:00:00Z", "@type": "xsd:dateTime" }
                }
              ]
            }]
          }]
        }"#;
        let ingested = ingest_policy(doc).expect("odrl:andSequence must ingest, not fail closed");
        let constraint = ingested.policy.permissions[0].constraints[0].clone();
        assert_eq!(
            constraint.and_sequence,
            Some(vec![
                Constraint::new("dateTime", Operator::Gteq, "2026-01-01T00:00:00Z"),
                Constraint::new("dateTime", Operator::Lteq, "2026-12-31T06:00:00Z"),
            ]),
            "the two andSequence children must both be present, and in the same order the document gave them"
        );
    }

    #[test]
    fn an_odrl_inherit_from_value_ingests_into_wire_policys_inherit_from_field() {
        // `engine::wire::resolve_inherit_from` already walks
        // `WirePolicy.inherit_from` and replicates a named parent's rules
        // and party fields into the child (`wire.rs`'s own doc comment on
        // that function) — it has done so since before this adapter's
        // `policy_from` was written. But `policy_from` still hardcodes
        // `inherit_from: None` unconditionally, regardless of what the
        // document says, so a real DSP document naming a real parent policy
        // silently loses that edge on the way in: the child ingests as if
        // it had no parent at all, and evaluates alone rather than merged
        // with rules the offer's own author declared it inherits. This is
        // the ingestion-side half of the gap README.md's "What is warned
        // about rather than silently dropped" documents for
        // `odrl:inheritFrom` — a warning is not a substitute for actually
        // carrying the reference through.
        //
        // The referenced parent need not resolve to anything *in this same
        // document* — `ingest_policy` ingests exactly one policy node per
        // call, so the IRI is carried through uninterpreted, exactly as
        // `WirePolicy.inherit_from`'s own doc comment describes: resolution
        // against a request's full `policies` list is `engine::wire`'s job,
        // not this adapter's.
        let doc = r#"{
          "@context": "http://www.w3.org/ns/odrl.jsonld",
          "@type": "Offer",
          "@id": "urn:uuid:child-offer",
          "assigner": "did:web:provider.example",
          "target": "urn:asset:A",
          "inheritFrom": "urn:uuid:parent-policy-a",
          "permission": [{ "action": "use" }]
        }"#;
        let ingested =
            ingest_policy(doc).expect("a policy declaring odrl:inheritFrom must still ingest");
        assert_eq!(
            ingested.policy.inherit_from,
            Some(vec!["urn:uuid:parent-policy-a".to_string()]),
            "the referenced parent's IRI must be carried through, uncompacted, not dropped to None"
        );
    }

    #[test]
    fn several_odrl_inherit_from_values_ingest_in_document_order() {
        // Information Model §2.9 puts no cardinality limit of one on
        // `odrl:inheritFrom` — `WirePolicy.inherit_from` is itself an
        // `Option<Vec<String>>` for exactly that reason (`wire.rs`: "the
        // `id`s of zero or more parent policies"), and
        // `engine::wire::resolve_one` already folds every named parent's
        // rules and conflict values transitively, one `parent_id` at a
        // time, in the order `parent_ids` lists them. A multi-parent child
        // is therefore a real, already-supported shape on the `engine`
        // side, not a hypothetical this adapter can leave untested. Two
        // distinct parent IRIs, deliberately not alphabetical, so a fix
        // that silently sorted them (or kept only the first, as a
        // single-value assumption would) still fails this test even though
        // both would look identical to a reader skimming past order.
        let doc = r#"{
          "@context": "http://www.w3.org/ns/odrl.jsonld",
          "@type": "Offer",
          "@id": "urn:uuid:child-offer",
          "assigner": "did:web:provider.example",
          "target": "urn:asset:A",
          "inheritFrom": ["urn:uuid:parent-policy-b", "urn:uuid:parent-policy-a"],
          "permission": [{ "action": "use" }]
        }"#;
        let ingested = ingest_policy(doc)
            .expect("a policy declaring several odrl:inheritFrom values must still ingest");
        assert_eq!(
            ingested.policy.inherit_from,
            Some(vec![
                "urn:uuid:parent-policy-b".to_string(),
                "urn:uuid:parent-policy-a".to_string()
            ]),
            "both parents must be present, and in the same order the document gave them"
        );
    }

    #[test]
    fn a_declared_odrl_conflict_value_ingests_into_wire_policys_conflict_field() {
        // `engine::decision::ConflictStrategy` really is consulted by
        // `decide` now (see `conflicting_rules`/`decide` in
        // `engine/src/decision.rs`), and `WirePolicy::conflict` mirrors it
        // field for field -- but `policy_from` still hardcodes
        // `conflict: ConflictStrategy::default()` unconditionally, exactly
        // the way it used to hardcode `inherit_from: None`. A document that
        // actually declares `"conflict": "perm"` therefore ingests as if it
        // had declared nothing at all, and a policy whose author wrote
        // `perm` to make a matching permission win over a matching
        // prohibition gets evaluated under `invalid` instead -- the
        // opposite answer, silently.
        // `a_declared_odrl_conflict_term_is_warned_about_rather_than_silently_dropped`
        // above documents that this loss is at least *warned* about; this
        // test is the ingestion half that warning is not a substitute for.
        //
        // `odrl:conflict` is `@type: @vocab` in the bundled context (like
        // `action`/`leftOperand`, unlike the IRI-typed `inheritFrom`), so a
        // real fix reads it with the same compaction convention those
        // fields already use -- `first_string` + `compact`, not a new
        // helper -- and the three cases below are exactly ODRL 2.2's own
        // `odrl:ConflictTerm` enumeration, nothing invented.
        for (term, expected) in [
            ("perm", ConflictStrategy::Perm),
            ("prohibit", ConflictStrategy::Prohibit),
            ("invalid", ConflictStrategy::Invalid),
        ] {
            let doc = format!(
                r#"{{
                  "@context": "http://www.w3.org/ns/odrl.jsonld",
                  "@type": "Offer",
                  "@id": "urn:uuid:conflicting-offer",
                  "assigner": "did:web:provider.example",
                  "target": "urn:asset:A",
                  "conflict": "{term}",
                  "permission": [{{ "action": "use" }}],
                  "prohibition": [{{ "action": "use" }}]
                }}"#
            );
            let ingested =
                ingest_policy(&doc).expect("a policy declaring odrl:conflict must still ingest");
            assert_eq!(
                ingested.policy.conflict, expected,
                "\"conflict\": \"{term}\" must ingest to {expected:?}, not silently fall back to \
                 the engine's own default"
            );
        }
    }

    #[test]
    fn no_odrl_conflict_term_leaves_wire_policys_conflict_at_the_engines_own_default() {
        // The regression guard for the common case: the overwhelming
        // majority of fixtures in this workspace (both DSP fixtures above
        // included) declare no `odrl:conflict` at all, and a fix that reads
        // the term must not start inventing a strategy for a document that
        // never named one -- `ConflictStrategy::default()` (`invalid`) has
        // to keep meaning "the document said nothing", exactly as
        // `WirePolicy::conflict`'s own doc comment states.
        let doc = r#"{
          "@context": "http://www.w3.org/ns/odrl.jsonld",
          "@type": "Offer",
          "@id": "urn:uuid:no-conflict-offer",
          "assigner": "did:web:provider.example",
          "target": "urn:asset:A",
          "permission": [{ "action": "use" }]
        }"#;
        let ingested =
            ingest_policy(doc).expect("a policy declaring no odrl:conflict must still ingest");
        assert_eq!(
            ingested.policy.conflict,
            ConflictStrategy::default(),
            "no odrl:conflict term in the document must still map to the engine's own default"
        );
    }

    #[test]
    fn a_rule_given_as_a_bare_reference_is_an_error_not_a_silently_skipped_rule() {
        // A rule stated as `{"@id": …}` points at a rule body defined in
        // some document this adapter does not resolve. Skipping it drops a
        // whole prohibition on the floor, which is the fail-open direction
        // and precisely the class of silent loss every other unmappable
        // construct here is an error for.
        let doc = r#"{
          "@context": "https://w3id.org/dspace/2024/1/context.json",
          "@type": "odrl:Offer",
          "odrl:permission": [{ "odrl:action": "odrl:use" }],
          "odrl:prohibition": [{ "@id": "urn:uuid:rule-defined-elsewhere" }]
        }"#;
        assert_eq!(
            ingest_policy(doc),
            Err(IngestError::RuleIsABareReference(
                "prohibition".to_string(),
                "urn:uuid:rule-defined-elsewhere".to_string()
            ))
        );
    }

    #[test]
    fn several_policy_nodes_in_one_document_is_a_named_error_listing_them() {
        // A whole catalog carries many offers. Picking the first would be a
        // guess at "which offer applies", which is a separate question with
        // its own answer, so this crate declines rather than guessing.
        let doc = r#"{
          "@context": "http://www.w3.org/ns/odrl.jsonld",
          "@type": "Asset",
          "hasPolicy": [
            { "@id": "urn:uuid:offer-a", "@type": "Offer", "permission": [{ "action": "use" }] },
            { "@id": "urn:uuid:offer-b", "@type": "Offer", "permission": [{ "action": "print" }] }
          ]
        }"#;
        assert_eq!(
            ingest_policy(doc),
            Err(IngestError::SeveralPolicyNodes(vec![
                "urn:uuid:offer-a".to_string(),
                "urn:uuid:offer-b".to_string()
            ]))
        );
    }

    #[test]
    fn minimal_config_declares_every_action_the_ingested_policy_names() {
        // Without this the engine answers `Error` for the first rule naming
        // an action nothing declared (Section 4.4). It is a floor, not a
        // profile: no `odrl:includedIn` edges, because a contract policy
        // declares no action taxonomy.
        let ingested = ingest_policy(DSP_2024_1).unwrap();
        let config = minimal_config(&ingested.policy, DutyMode::Advise, Behaviour::Closed);
        let declared: Vec<&str> = config.actions.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(declared, vec!["distribute", "inform", "print", "use"]);
        assert!(
            config.actions.iter().all(|a| a.included_in.is_none()),
            "a contract policy declares no action taxonomy, so no includedIn edge may be invented"
        );
        assert_eq!(config.duty_mode, DutyMode::Advise);
        assert_eq!(config.behaviour, Behaviour::Closed);
    }

    #[test]
    fn the_ingested_policy_decides_end_to_end_through_the_engine() {
        let ingested = ingest_policy(DSP_2024_1).unwrap();
        let claims: Claims = [
            ("dateTime".to_string(), "2026-01-01T00:00:00Z".into()),
            ("purpose".to_string(), "odrl:internal-use-only".into()),
        ]
        .into_iter()
        .collect();

        let allow = request_for(
            &ingested.policy,
            OFFER_TARGET,
            "use",
            claims.clone(),
            DutyMode::Advise,
            Behaviour::Closed,
        );
        let response = evaluate_request(&allow);
        assert_eq!(
            response.decision,
            WireDecision::Allow,
            "reason: {}",
            response.reason
        );
        assert_eq!(
            response.reason,
            "permission[0] of policy 'urn:uuid:d526561f-528e-4d5a-ae12-9a9dd9b7a815' matched: \
             action 'use' on target 'urn:uuid:3dd1add8-4d2d-569e-d634-8394a8836a88': \
             (dateTime lteq 2026-12-31T06:00:00Z && purpose eq odrl:internal-use-only)"
        );

        // The prohibition targets a different asset, so the same claims
        // asking to distribute *that* asset are denied — the per-rule
        // `odrl:target` the offer really carries, evaluated as written.
        let deny = request_for(
            &ingested.policy,
            PROHIBITION_TARGET,
            "distribute",
            [("https://example.org/claims/region".to_string(), "US".into())]
                .into_iter()
                .collect(),
            DutyMode::Advise,
            Behaviour::Closed,
        );
        assert_eq!(evaluate_request(&deny).decision, WireDecision::Deny);
    }

    #[test]
    fn a_request_built_from_an_ingested_policy_serializes_deterministically() {
        // `engine::Claims` is `HashMap`-backed, so a `Request` printed by
        // this crate's CLI must go through `serde_json::to_value` (this
        // workspace's `serde_json::Value::Object` is a `BTreeMap`; no crate
        // here enables `preserve_order`). A previously-shipped bug in this
        // workspace was exactly a non-deterministic export from skipping
        // that step, so this rebuilds the claims map from scratch each time
        // — a fresh `HashMap` gets a fresh `RandomState`, so a
        // direct-serialization regression would show up here.
        let ingested = ingest_policy(DSP_2024_1).unwrap();
        let render = || {
            let claims: Claims = [
                ("dateTime".to_string(), "2026-01-01T00:00:00Z".into()),
                ("purpose".to_string(), "odrl:internal-use-only".into()),
                ("https://example.org/claims/region".to_string(), "DE".into()),
                ("sub".to_string(), "alice".into()),
                ("scope".to_string(), "catalog:read".into()),
            ]
            .into_iter()
            .collect();
            let req = request_for(
                &ingested.policy,
                OFFER_TARGET,
                "use",
                claims,
                DutyMode::Advise,
                Behaviour::Closed,
            );
            serde_json::to_string_pretty(&serde_json::to_value(&req).unwrap()).unwrap()
        };
        let first = render();
        for _ in 0..4 {
            assert_eq!(
                render(),
                first,
                "canonicalized Request JSON must be byte-identical every time"
            );
        }
    }

    // -- odrl:duty / odrl:consequence / odrl:remedy ingestion -------------

    #[test]
    fn a_permission_naming_odrl_duty_ingests_it_instead_of_being_dropped() {
        // The task's own distinguishing example: a permission genuinely
        // gated on a duty to compensate.
        let doc = r#"{
          "@context": "http://www.w3.org/ns/odrl.jsonld",
          "@type": "Offer",
          "@id": "urn:uuid:duty-offer",
          "assigner": "did:web:provider.example",
          "target": "urn:asset:A",
          "permission": [{
            "action": "use",
            "duty": [{ "action": "compensate" }]
          }]
        }"#;
        let ingested = ingest_policy(doc).expect("must ingest");
        assert_eq!(
            ingested.policy.permissions[0].duty,
            vec![Rule::new("compensate", vec![])],
            "odrl:duty must be ingested into engine::Rule::duty, not dropped"
        );
        assert!(
            ingested.warnings.iter().all(|w| !w.contains("dropped")),
            "a genuinely mappable odrl:duty must not warn that it was dropped: {:?}",
            ingested.warnings
        );

        // Before this fix, `Rule::duty` was always empty regardless of the
        // document, so `DutyMode::Deny` had nothing to gate on and this
        // Allowed unconditionally -- exactly as if the duty had never
        // existed.
        let req = request_for(
            &ingested.policy,
            "urn:asset:A",
            "use",
            Claims::new(),
            DutyMode::Deny,
            Behaviour::Open,
        );
        let response = evaluate_request(&req);
        assert_eq!(
            response.decision,
            WireDecision::Deny,
            "an unconstrained odrl:duty this engine has no claims-based way to confirm must stay \
             unresolved, and DutyMode::Deny must withhold the grant it gates -- reason: {}",
            response.reason
        );
        assert!(
            response
                .duties
                .iter()
                .any(|d| d.action == "compensate" && !d.resolved),
            "the outstanding duty must be reported in the response: {:?}",
            response.duties
        );
    }

    #[test]
    fn a_permission_gated_on_a_constrained_duty_denies_unresolved_and_allows_once_satisfied() {
        let doc = r#"{
          "@context": "http://www.w3.org/ns/odrl.jsonld",
          "@type": "Offer",
          "@id": "urn:uuid:duty-gate",
          "assigner": "did:web:provider.example",
          "target": "urn:asset:A",
          "permission": [{
            "action": "use",
            "duty": [{
              "action": "compensate",
              "constraint": [{ "leftOperand": "payment", "operator": "eq", "rightOperand": "received" }]
            }]
          }]
        }"#;
        let ingested = ingest_policy(doc).expect("must ingest");
        assert_eq!(
            ingested.policy.permissions[0].duty.len(),
            1,
            "the duty must be ingested"
        );
        assert_eq!(ingested.policy.permissions[0].duty[0].constraints.len(), 1);

        let unresolved = request_for(
            &ingested.policy,
            "urn:asset:A",
            "use",
            Claims::new(),
            DutyMode::Deny,
            Behaviour::Open,
        );
        assert_eq!(evaluate_request(&unresolved).decision, WireDecision::Deny);

        let satisfied: Claims = [("payment".to_string(), "received".into())]
            .into_iter()
            .collect();
        let resolved = request_for(
            &ingested.policy,
            "urn:asset:A",
            "use",
            satisfied,
            DutyMode::Deny,
            Behaviour::Open,
        );
        assert_eq!(
            evaluate_request(&resolved).decision,
            WireDecision::Allow,
            "the same duty, satisfied from claims, must let the permission it gates grant"
        );
    }

    #[test]
    fn a_prohibition_naming_odrl_remedy_ingests_it_instead_of_being_silently_ignored() {
        let doc = r#"{
          "@context": "http://www.w3.org/ns/odrl.jsonld",
          "@type": "Offer",
          "@id": "urn:uuid:remedy-offer",
          "assigner": "did:web:provider.example",
          "target": "urn:asset:A",
          "prohibition": [{
            "action": "distribute",
            "remedy": [{ "action": "notify" }]
          }]
        }"#;
        let ingested = ingest_policy(doc).expect("must ingest");
        assert_eq!(
            ingested.policy.prohibitions[0].remedy,
            vec![Rule::new("notify", vec![])],
            "odrl:remedy must be ingested into engine::Rule::remedy, not dropped"
        );

        let req = request_for(
            &ingested.policy,
            "urn:asset:A",
            "distribute",
            Claims::new(),
            DutyMode::Advise,
            Behaviour::Open,
        );
        let response = evaluate_request(&req);
        assert_eq!(
            response.decision,
            WireDecision::Deny,
            "the prohibition itself still denies"
        );
        assert!(
            response
                .duties
                .iter()
                .any(|d| d.action == "notify" && !d.resolved),
            "the unresolved remedy must be reported: {:?}",
            response.duties
        );
    }

    #[test]
    fn an_obligation_naming_odrl_consequence_ingests_it_instead_of_being_dropped() {
        let doc = r#"{
          "@context": "http://www.w3.org/ns/odrl.jsonld",
          "@type": "Offer",
          "@id": "urn:uuid:consequence-offer",
          "assigner": "did:web:provider.example",
          "target": "urn:asset:A",
          "permission": [{ "action": "use" }],
          "obligation": [{
            "action": "notify",
            "consequence": [{ "action": "compensate" }]
          }]
        }"#;
        let ingested = ingest_policy(doc).expect("must ingest");
        assert_eq!(
            ingested.policy.obligations[0].consequence,
            Some(Box::new(Rule::new("compensate", vec![]))),
            "odrl:consequence must be ingested into engine::Rule::consequence, not dropped"
        );

        // The obligation's own action ("notify") is unconstrained, so it
        // never resolves either; its consequence is what `outstanding_duty`
        // reports once it doesn't, and a policy-level obligation denies
        // outright under DutyMode::Deny regardless of which permission was
        // requested.
        let req = request_for(
            &ingested.policy,
            "urn:asset:A",
            "use",
            Claims::new(),
            DutyMode::Deny,
            Behaviour::Open,
        );
        let response = evaluate_request(&req);
        assert_eq!(response.decision, WireDecision::Deny);
        assert!(
            response
                .duties
                .iter()
                .any(|d| d.action == "compensate" && !d.resolved),
            "the consequence successor must be the duty actually reported once the obligation \
             itself is unresolved: {:?}",
            response.duties
        );
    }

    #[test]
    fn an_odrl_consequence_chain_deeper_than_max_consequence_depth_is_bounded_at_ingestion() {
        // A chain 6 links deep, one unique action per link, so the exact
        // point of truncation is unambiguous. `rule_from`'s own call into
        // `consequence_from` starts the chain at depth 0, so — mirroring
        // `engine::decision::outstanding_duty_at`'s own depth walk, which
        // this ingestion-time bound exists to match — links c1..c4 (depths
        // 0..3) must be ingested and c5/c6 (depths 4 and 5) must not.
        let mut duty = r#"{ "action": "c6" }"#.to_string();
        for i in (1..=5).rev() {
            duty = format!(r#"{{ "action": "c{i}", "consequence": [{duty}] }}"#);
        }
        let doc = format!(
            r#"{{
          "@context": "http://www.w3.org/ns/odrl.jsonld",
          "@type": "Offer",
          "@id": "urn:uuid:deep-consequence-offer",
          "assigner": "did:web:provider.example",
          "target": "urn:asset:A",
          "permission": [{{ "action": "use" }}],
          "obligation": [{{
            "action": "c0",
            "consequence": [{duty}]
          }}]
        }}"#
        );
        let ingested = ingest_policy(&doc).expect("must ingest");

        let mut actions = Vec::new();
        let mut next = ingested.policy.obligations[0].consequence.as_deref();
        while let Some(rule) = next {
            actions.push(rule.action.clone());
            next = rule.consequence.as_deref();
        }
        assert_eq!(
            actions,
            vec!["c1", "c2", "c3", "c4"],
            "MAX_CONSEQUENCE_DEPTH ({MAX_CONSEQUENCE_DEPTH}) links must be ingested and no \
             more — c5/c6 must be dropped, not built into a Rule engine's own \
             outstanding_duty_at would never fully walk anyway: {actions:?}"
        );
        assert!(
            ingested
                .warnings
                .iter()
                .any(|w| w.contains("MAX_CONSEQUENCE_DEPTH") && w.contains("dropped")),
            "dropping a chain past MAX_CONSEQUENCE_DEPTH must be warned, not silent: {:?}",
            ingested.warnings
        );
    }

    #[test]
    fn a_permissions_duty_naming_more_than_one_target_is_not_silently_truncated() {
        // Confirmed audit finding: `duty_from`'s `first_string(node,
        // "target")` truncates a duty naming several targets exactly the
        // same way the policy-level pushdown above used to, with no
        // warning either. N5 (`expand_compound_rules`) previously only
        // rewrote `permission`/`prohibition`/`obligation`; a Duty is itself
        // a Rule in the ODRL model, so it must participate too.
        let doc = r#"{
          "@context": "http://www.w3.org/ns/odrl.jsonld",
          "@type": "Offer",
          "@id": "urn:uuid:duty-multi-target",
          "assigner": "did:web:provider.example",
          "target": "urn:asset:A",
          "permission": [{
            "action": "use",
            "duty": [{ "action": "compensate", "target": ["urn:asset:X", "urn:asset:Y"] }]
          }]
        }"#;
        let ingested = ingest_policy(doc).expect("must ingest");
        assert_eq!(
            ingested.policy.permissions[0].duty,
            vec![
                Rule::targeting("compensate", "urn:asset:X", vec![]),
                Rule::targeting("compensate", "urn:asset:Y", vec![]),
            ],
            "warnings: {:?}",
            ingested.warnings
        );
    }

    #[test]
    fn odrl_duty_odrl_remedy_odrl_consequence_in_the_wrong_domain_are_dropped_with_a_named_warning()
    {
        // odrl:duty's domain is Permission, not Prohibition; putting one on
        // a prohibition is an unmappable shape, not silently ignorable.
        let doc = r#"{
          "@context": "http://www.w3.org/ns/odrl.jsonld",
          "@type": "Offer",
          "@id": "urn:uuid:wrong-domain",
          "assigner": "did:web:provider.example",
          "target": "urn:asset:A",
          "prohibition": [{
            "action": "distribute",
            "duty": [{ "action": "compensate" }]
          }]
        }"#;
        let ingested = ingest_policy(doc).expect("must ingest");
        assert!(ingested.policy.prohibitions[0].duty.is_empty());
        assert!(
            ingested
                .warnings
                .iter()
                .any(|w| w.contains("odrl:duty") && w.contains("odrl:Permission")),
            "a wrong-domain odrl:duty must be named in a warning, not silently dropped: {:?}",
            ingested.warnings
        );
    }

    #[test]
    fn a_policy_level_odrl_action_is_pushed_down_onto_a_rule_naming_none_of_its_own() {
        // Information Model §2.7.1 "Compact Policy": shared properties MAY
        // include "One or many `action` properties" declared once at the
        // Policy level, with the normative processing step "Replicate these
        // properties in the Rule" for every Rule lacking its own -- the same
        // pushdown `policy_target` above already gets, now given to
        // `odrl:action` too.
        //
        // This is the spec's own Example 28, verbatim (`target`, `assigner`
        // and `action` stated once at the Policy level; each `permission`
        // entry carries only its own `assignee`). Before this fix,
        // `ingest_policy` failed this exact document outright with
        // `IngestError::RuleWithoutAction("permission")`.
        let doc = r#"{
          "@context": "http://www.w3.org/ns/odrl.jsonld",
          "@type": "Policy",
          "uid": "http://example.com/policy:8888",
          "target": "http://example.com/music/1999.mp3",
          "assigner": "http://example.com/org/sony-music",
          "action": "play",
          "permission": [
            { "assignee": "http://example.com/people/billie" },
            { "assignee": "http://example.com/people/murphy" }
          ]
        }"#;
        let ingested =
            ingest_policy(doc).expect("Example 28 must ingest, not fail with RuleWithoutAction");
        assert_eq!(ingested.policy.permissions.len(), 2);
        for permission in &ingested.policy.permissions {
            assert_eq!(permission.action, "play");
            assert_eq!(
                permission.target.as_deref(),
                Some("http://example.com/music/1999.mp3")
            );
        }
    }

    #[test]
    fn a_rules_own_odrl_action_wins_over_a_differing_policy_level_default() {
        // The pushdown only fills in for a Rule naming none of its own --
        // exactly `policy_target`'s existing precedence, mirrored for
        // `odrl:action`.
        let doc = r#"{
          "@context": "http://www.w3.org/ns/odrl.jsonld",
          "@type": "Offer",
          "@id": "urn:uuid:action-precedence",
          "assigner": "did:web:provider.example",
          "target": "urn:asset:A",
          "action": "play",
          "permission": [{ "action": "use" }]
        }"#;
        let ingested = ingest_policy(doc).expect("must ingest");
        assert_eq!(ingested.policy.permissions[0].action, "use");
    }

    // -- N5: expansion of compound rules (paper §3.1) ----------------------
    //
    // See docs/spikes/2026-09-24-odrl-policy-validation-atomization-gap-analysis.md
    // in the `dataspace` repo ("Design 2 — N5") for the full design this
    // implements. `action_from` (above) today keeps only `values.first()`
    // of a rule naming several `odrl:action`s, pushing a warning instead of
    // carrying the rest through -- and `first_string(node, "target")` does
    // the same for a multi-valued `odrl:target`, with no warning at all.
    // N5 closes both: a rule naming N actions and/or M targets expands into
    // N*M atomic rules before `rule_from`/`action_from` ever see it, so
    // neither truncation path is reachable for a top-level permission,
    // prohibition or obligation any longer.

    #[test]
    fn a_compact_policy_with_a_two_action_rule_normalizes_to_figure_2s_two_atomic_rules() {
        // Paper (Molino-Peña, Slabbinck, García, Ruiz-Cortés, Esteves;
        // NXDG 2026) §3.1, Figure 2, verbatim: a policy-level `odrl:target`
        // and one rule naming two actions normalizes to two atomic rules,
        // both carrying the policy-level target -- N5 composing with the
        // existing N4 pushdown for free, since each atomic clone still
        // lacks its own target exactly as the original rule did.
        let doc = r#"{
          "@context": "http://www.w3.org/ns/odrl.jsonld",
          "@type": "Set",
          "@id": "urn:policy:1",
          "assigner": "did:web:provider.example",
          "target": "urn:asset:resourceX",
          "permission": [{ "action": ["read", "modify"] }]
        }"#;
        let ingested = ingest_policy(doc).expect("must ingest");
        assert_eq!(
            ingested.policy.permissions,
            vec![
                Rule::targeting("read", "urn:asset:resourceX", vec![]),
                Rule::targeting("modify", "urn:asset:resourceX", vec![]),
            ]
        );
        assert!(
            !ingested
                .warnings
                .iter()
                .any(|w| w.contains("only the first is ingested")),
            "N5 must expand the compound rule instead of truncating it: {:?}",
            ingested.warnings
        );
    }

    #[test]
    fn a_rule_naming_two_targets_expands_into_two_atomic_rules_instead_of_silently_truncating() {
        // The sibling gap N5 also closes: `first_string(node, "target")`
        // used to take `.first()` of a multi-valued `odrl:target`
        // unconditionally, with no warning at all -- strictly less signal
        // than the already-known action-truncation gap above.
        let doc = r#"{
          "@context": "http://www.w3.org/ns/odrl.jsonld",
          "@type": "Offer",
          "@id": "urn:uuid:two-targets",
          "assigner": "did:web:provider.example",
          "permission": [{ "action": "use", "target": ["urn:asset:A", "urn:asset:B"] }]
        }"#;
        let ingested = ingest_policy(doc).expect("must ingest");
        assert_eq!(
            ingested.policy.permissions,
            vec![
                Rule::targeting("use", "urn:asset:A", vec![]),
                Rule::targeting("use", "urn:asset:B", vec![]),
            ]
        );
    }

    #[test]
    fn a_policy_level_target_naming_more_than_one_asset_is_not_silently_truncated() {
        // Confirmed audit finding: `policy_target = first_string(node,
        // "target")` in `policy_from` is a bare `.first()`, no length
        // check, no warning -- unlike `policy_action_from`, which at least
        // warns when the policy names more than one action. A policy
        // declaring several targets at its own level used to keep only the
        // first, silently dropping every rule that should have applied to
        // the rest -- including a prohibition, the exact fail-open
        // direction this crate's own README calls out elsewhere.
        let doc = r#"{
          "@context": "http://www.w3.org/ns/odrl.jsonld",
          "@type": "Offer",
          "@id": "urn:uuid:multi-target-policy",
          "assigner": "did:web:provider.example",
          "target": ["urn:asset:A", "urn:asset:B"],
          "permission": [{ "action": "use" }],
          "prohibition": [{ "action": "distribute" }]
        }"#;
        let ingested = ingest_policy(doc)
            .expect("a policy with a multi-valued policy-level target must still ingest");
        assert_eq!(
            ingested.policy.permissions,
            vec![
                Rule::targeting("use", "urn:asset:A", vec![]),
                Rule::targeting("use", "urn:asset:B", vec![]),
            ],
            "warnings: {:?}",
            ingested.warnings
        );
        assert_eq!(
            ingested.policy.prohibitions,
            vec![
                Rule::targeting("distribute", "urn:asset:A", vec![]),
                Rule::targeting("distribute", "urn:asset:B", vec![]),
            ],
            "the prohibition must not silently vanish for urn:asset:B: warnings {:?}",
            ingested.warnings
        );
    }

    #[test]
    fn the_real_tdac_three_action_permission_ingests_to_three_atomic_permissions_not_one() {
        // examples/tdac-api-terms-normalized.json, permission[1]: a real
        // EDC-originated offer whose second permission names three actions
        // (aggregate/derive/print) at its own level, no rule-level target
        // of its own -- so N4's existing policy-level target pushdown
        // ("https://datappeal.io/asset:tdac-api-data") must reach every one
        // of the three post-N5 atomic rules, not just the first. Before N5,
        // `ingest_policy` silently kept only `aggregate`.
        let ingested = ingest_policy(TDAC_NORMALIZED).expect("must ingest");
        let actions: Vec<&str> = ingested
            .policy
            .permissions
            .iter()
            .map(|r| r.action.as_str())
            .collect();
        assert!(actions.contains(&"aggregate"), "actions: {actions:?}");
        assert!(
            actions.contains(&"derive"),
            "derive must survive N5, not be dropped: {actions:?}"
        );
        assert!(
            actions.contains(&"print"),
            "print must survive N5, not be dropped: {actions:?}"
        );
        for name in ["aggregate", "derive", "print"] {
            let rule = ingested
                .policy
                .permissions
                .iter()
                .find(|r| r.action == name)
                .unwrap_or_else(|| panic!("no rule for action {name:?}: {actions:?}"));
            assert_eq!(
                rule.target.as_deref(),
                Some("https://datappeal.io/asset:tdac-api-data")
            );
        }
        // permission[2] (display/present/distribute/archive) additionally
        // proves N5 preserves a rule's OWN target rather than overriding it
        // with the policy-level one.
        for name in ["display", "present", "distribute", "archive"] {
            let rule = ingested
                .policy
                .permissions
                .iter()
                .find(|r| r.action == name)
                .unwrap_or_else(|| panic!("no rule for action {name:?}: {actions:?}"));
            assert_eq!(
                rule.target.as_deref(),
                Some("https://datappeal.io/asset:derived-report")
            );
        }
        assert_eq!(
            ingested.policy.permissions.len(),
            8,
            "1 (read) + 3 (aggregate/derive/print) + 4 (display/present/distribute/archive)"
        );
        assert_eq!(
            ingested.policy.prohibitions.len(),
            10,
            "1 (display) + 2 (archive/index) + 4 (sell/transfer/give/grantUse) + \
             1 (the single-action Action-node prohibition) + 2 (extract/reproduce)"
        );
        assert!(
            !ingested
                .warnings
                .iter()
                .any(|w| w.contains("only the first is ingested")),
            "the old truncation warning must no longer fire once N5 exists: {:?}",
            ingested.warnings
        );
    }

    // -- N1: internalization of external references (paper §3.1) ----------
    //
    // See docs/spikes/2026-09-24-odrl-policy-validation-atomization-gap-analysis.md
    // in the `dataspace` repo ("Design 1 — N1") for the full design. The
    // odrl:hasPolicy half is always observable through `ingest_policy` /
    // `WirePolicy`. The odrl:assigneeOf / odrl:assignerOf half is
    // observable here too, but only when the reference names the *policy*
    // node itself (`policy_from` reads `WirePolicy.assignee`/`.assigner`
    // straight off it) -- see jsonld.rs's own doc comment on
    // `internalize_inverse_properties` for the rule-node case, which has
    // no field to route into and stays tested at the JSON-LD `Node` level
    // instead, in jsonld.rs's own test module.

    #[test]
    fn a_policy_level_odrl_assignee_of_reaches_wire_policys_assignee_field() {
        // Confirmed audit finding: this was real, shipped behaviour with
        // zero test coverage. `internalize_inverse_properties` injects
        // onto whatever node carries the referenced `@id` -- it has no
        // notion of "a rule" versus "the policy" -- so
        // `<party> odrl:assigneeOf <agreement>` (legal ODRL: the Agreement
        // class requires exactly one assignee per the Information Model)
        // really does reach `WirePolicy.assignee` today. That field is
        // load-bearing at evaluation (`engine::wire`'s
        // `party_role_mismatch`: `None` skips party scoping entirely,
        // `Some` activates it), so this was silently able to change which
        // claims-based party an Agreement is scoped to. The party is
        // nested under an unrelated custom-prefixed property
        // (`ex:party`), not `odrl:assignee` itself, so this test proves
        // the *inverse* reference is what populates the field, not a
        // coincidentally-present direct declaration.
        let doc = r#"{
          "@context": ["http://www.w3.org/ns/odrl.jsonld", {"ex": "https://example.org/ns#"}],
          "@type": "Agreement",
          "@id": "urn:uuid:agreement-a",
          "assigner": "did:web:provider.example",
          "permission": [{ "action": "use", "target": "urn:asset:A" }],
          "ex:party": {
            "@id": "urn:party:consumer",
            "@type": "Party",
            "assigneeOf": { "@id": "urn:uuid:agreement-a" }
          }
        }"#;
        let ingested = ingest_policy(doc).expect("must ingest");
        assert_eq!(
            ingested.policy.assignee.as_deref(),
            Some("urn:party:consumer"),
            "warnings: {:?}",
            ingested.warnings
        );
    }

    #[test]
    fn a_policy_level_odrl_assigner_of_reaches_wire_policys_assigner_field() {
        // Same gap, the odrl:assignerOf / WirePolicy.assigner half.
        let doc = r#"{
          "@context": ["http://www.w3.org/ns/odrl.jsonld", {"ex": "https://example.org/ns#"}],
          "@type": "Agreement",
          "@id": "urn:uuid:agreement-b",
          "permission": [{ "action": "use", "target": "urn:asset:A" }],
          "ex:party": {
            "@id": "urn:party:provider",
            "@type": "Party",
            "assignerOf": { "@id": "urn:uuid:agreement-b" }
          }
        }"#;
        let ingested = ingest_policy(doc).expect("must ingest");
        assert_eq!(
            ingested.policy.assigner, "urn:party:provider",
            "warnings: {:?}",
            ingested.warnings
        );
    }

    #[test]
    fn an_asset_stated_haspolicy_target_pushes_down_onto_every_rule_naming_none_of_its_own() {
        // N1 then the existing N4 pushdown, composed: the asset is never
        // mentioned as odrl:target anywhere in the policy itself, only as
        // the subject of hasPolicy -- exactly the "policy attached to an
        // asset in a catalog entry" shape a real DSP catalog uses. Same
        // inline-nesting document shape this crate's own
        // `several_policy_nodes_in_one_document_is_a_named_error_listing_them`
        // test already uses for `hasPolicy`, just with one offer instead of
        // two.
        let doc = r#"{
          "@context": "http://www.w3.org/ns/odrl.jsonld",
          "@type": "Asset",
          "@id": "urn:asset:tdac-api-data",
          "hasPolicy": {
            "@id": "urn:uuid:offer-a",
            "@type": "Offer",
            "assigner": "did:web:provider.example",
            "permission": [{ "action": "use" }]
          }
        }"#;
        let ingested = ingest_policy(doc).expect("must ingest");
        assert_eq!(
            ingested.policy.permissions,
            vec![Rule::targeting("use", "urn:asset:tdac-api-data", vec![])],
            "warnings: {:?}",
            ingested.warnings
        );
    }

    // -- Inconsistency detection (paper §3.3) -------------------------------
    //
    // See docs/spikes/2026-09-24-odrl-policy-validation-atomization-gap-analysis.md
    // in the `dataspace` repo ("Design 3 — inconsistency detection") for
    // the full design. Structural checks over an already-ingested
    // `WirePolicy` -- no evaluation, no claims needed for any of them.

    #[test]
    fn a_permission_and_prohibition_over_the_same_assignee_action_and_target_is_a_potential_conflict(
    ) {
        // Paper §3.3, Figure 4, verbatim.
        let doc = r#"{
          "@context": "http://www.w3.org/ns/odrl.jsonld",
          "@type": "Set",
          "@id": "urn:policy:1",
          "assigner": "did:web:provider.example",
          "assignee": "urn:party:alice",
          "permission": [{ "action": "modify", "target": "urn:asset:resourceX" }],
          "prohibition": [{ "action": "modify", "target": "urn:asset:resourceX" }]
        }"#;
        let ingested = ingest_policy(doc).expect("must ingest");
        assert_eq!(
            ingested.inconsistencies,
            vec![Inconsistency::PermissionProhibitionPotentialConflict {
                permission: RuleSlot::Permission(0),
                prohibition: RuleSlot::Prohibition(0),
                action: "modify".to_string(),
                target: Some("urn:asset:resourceX".to_string()),
            }]
        );
    }

    #[test]
    fn a_permission_and_prohibition_over_different_targets_is_not_a_conflict() {
        // Control for the test above: same action, different target must
        // not be flagged.
        let doc = r#"{
          "@context": "http://www.w3.org/ns/odrl.jsonld",
          "@type": "Offer",
          "@id": "urn:uuid:no-conflict",
          "assigner": "did:web:provider.example",
          "permission": [{ "action": "modify", "target": "urn:asset:A" }],
          "prohibition": [{ "action": "modify", "target": "urn:asset:B" }]
        }"#;
        let ingested = ingest_policy(doc).expect("must ingest");
        assert!(
            ingested.inconsistencies.is_empty(),
            "inconsistencies: {:?}",
            ingested.inconsistencies
        );
    }

    #[test]
    fn an_obligation_and_prohibition_over_the_same_action_and_target_is_a_genuine_conflict() {
        let doc = r#"{
          "@context": "http://www.w3.org/ns/odrl.jsonld",
          "@type": "Offer",
          "@id": "urn:uuid:obligation-prohibition-conflict",
          "assigner": "did:web:provider.example",
          "obligation": [{ "action": "delete", "target": "urn:asset:X" }],
          "prohibition": [{ "action": "delete", "target": "urn:asset:X" }]
        }"#;
        let ingested = ingest_policy(doc).expect("must ingest");
        assert_eq!(
            ingested.inconsistencies,
            vec![Inconsistency::ObligationProhibitionConflict {
                obligation: RuleSlot::Obligation(0),
                prohibition: RuleSlot::Prohibition(0),
                action: "delete".to_string(),
                target: Some("urn:asset:X".to_string()),
            }]
        );
    }

    #[test]
    fn two_eq_constraints_on_one_rules_own_top_level_with_different_right_operands_is_unsatisfiable(
    ) {
        let doc = r#"{
          "@context": "http://www.w3.org/ns/odrl.jsonld",
          "@type": "Offer",
          "@id": "urn:uuid:unsatisfiable",
          "assigner": "did:web:provider.example",
          "permission": [{
            "action": "use",
            "constraint": [
              { "leftOperand": "purpose", "operator": "eq", "rightOperand": "a" },
              { "leftOperand": "purpose", "operator": "eq", "rightOperand": "b" }
            ]
          }]
        }"#;
        let ingested = ingest_policy(doc).expect("must ingest");
        assert_eq!(
            ingested.inconsistencies,
            vec![Inconsistency::UnsatisfiableConstraint {
                rule: RuleSlot::Permission(0),
                left_operand: "purpose".to_string(),
                right_operands: ("a".to_string(), "b".to_string()),
            }]
        );
    }

    #[test]
    fn an_untargeted_obligation_genuinely_colliding_with_a_targeted_prohibition_is_flagged() {
        // Confirmed audit finding: `detect_inconsistencies` compared
        // `target: Option<String>` for plain equality, but `None` means
        // "applies to every asset" per `Rule::target_applies`'s own doc
        // comment (`engine/src/decision.rs`: `self.target.as_deref()
        // .is_none_or(...)`) -- not "no asset". An untargeted obligation
        // genuinely collides with a prohibition naming a specific target
        // (the paper's own "genuine, unconditional" case), but the old
        // `None == Some(_)` comparison was always false, so this was never
        // flagged.
        let doc = r#"{
          "@context": "http://www.w3.org/ns/odrl.jsonld",
          "@type": "Offer",
          "@id": "urn:uuid:none-target-collision",
          "assigner": "did:web:provider.example",
          "obligation": [{ "action": "notify" }],
          "prohibition": [{ "action": "notify", "target": "urn:asset:A" }]
        }"#;
        let ingested = ingest_policy(doc).expect("must ingest");
        assert!(
            ingested.inconsistencies.iter().any(|i| matches!(
                i,
                Inconsistency::ObligationProhibitionConflict { action, target, .. }
                    if action == "notify" && target.as_deref() == Some("urn:asset:A")
            )),
            "inconsistencies: {:?}",
            ingested.inconsistencies
        );
    }

    #[test]
    fn an_untargeted_permission_genuinely_colliding_with_a_targeted_prohibition_is_flagged() {
        // Same gap, the permission/prohibition potential-conflict check.
        let doc = r#"{
          "@context": "http://www.w3.org/ns/odrl.jsonld",
          "@type": "Offer",
          "@id": "urn:uuid:none-target-collision-permission",
          "assigner": "did:web:provider.example",
          "permission": [{ "action": "read" }],
          "prohibition": [{ "action": "read", "target": "urn:asset:B" }]
        }"#;
        let ingested = ingest_policy(doc).expect("must ingest");
        assert!(
            ingested.inconsistencies.iter().any(|i| matches!(
                i,
                Inconsistency::PermissionProhibitionPotentialConflict { action, target, .. }
                    if action == "read" && target.as_deref() == Some("urn:asset:B")
            )),
            "inconsistencies: {:?}",
            ingested.inconsistencies
        );
    }

    #[test]
    fn two_eq_constraints_under_one_odrl_and_with_different_right_operands_is_unsatisfiable() {
        // Confirmed audit finding: `unsatisfiable_constraints_in` excluded
        // every logical top-level entry uniformly, including `odrl:and` --
        // but two Eq constraints on the same left_operand under a real
        // conjunction ARE genuinely unsatisfiable (unlike under `odrl:or`,
        // a disjunction, which the sibling test below correctly still does
        // not flag).
        let doc = r#"{
          "@context": "http://www.w3.org/ns/odrl.jsonld",
          "@type": "Offer",
          "@id": "urn:uuid:and-unsatisfiable",
          "assigner": "did:web:provider.example",
          "permission": [{
            "action": "use",
            "constraint": [{
              "and": [
                { "leftOperand": "purpose", "operator": "eq", "rightOperand": "research" },
                { "leftOperand": "purpose", "operator": "eq", "rightOperand": "commercial" }
              ]
            }]
          }]
        }"#;
        let ingested = ingest_policy(doc).expect("must ingest");
        assert_eq!(
            ingested.inconsistencies,
            vec![Inconsistency::UnsatisfiableConstraint {
                rule: RuleSlot::Permission(0),
                left_operand: "purpose".to_string(),
                right_operands: ("research".to_string(), "commercial".to_string()),
            }]
        );
    }

    #[test]
    fn two_eq_constraints_nested_inside_an_odrl_or_are_not_flagged_unsatisfiable() {
        // The check is scoped to a rule's own top-level constraints, not
        // descending into nested and/or/xone: two Eq constraints on
        // different values *inside* an odrl:or are exactly the intended
        // "alternative, not a joint requirement" shape, not a contradiction.
        let doc = r#"{
          "@context": "http://www.w3.org/ns/odrl.jsonld",
          "@type": "Offer",
          "@id": "urn:uuid:or-not-flagged",
          "assigner": "did:web:provider.example",
          "permission": [{
            "action": "use",
            "constraint": [{
              "or": [
                { "leftOperand": "purpose", "operator": "eq", "rightOperand": "a" },
                { "leftOperand": "purpose", "operator": "eq", "rightOperand": "b" }
              ]
            }]
          }]
        }"#;
        let ingested = ingest_policy(doc).expect("must ingest");
        assert!(
            ingested.inconsistencies.is_empty(),
            "inconsistencies: {:?}",
            ingested.inconsistencies
        );
    }

    #[test]
    fn two_constraints_with_the_same_right_operand_are_not_flagged_unsatisfiable() {
        // Control: two constraints agreeing on the value are not a
        // contradiction, regardless of how many share the left_operand.
        let doc = r#"{
          "@context": "http://www.w3.org/ns/odrl.jsonld",
          "@type": "Offer",
          "@id": "urn:uuid:agreeing-constraints",
          "assigner": "did:web:provider.example",
          "permission": [{
            "action": "use",
            "constraint": [
              { "leftOperand": "purpose", "operator": "eq", "rightOperand": "a" },
              { "leftOperand": "purpose", "operator": "eq", "rightOperand": "a" }
            ]
          }]
        }"#;
        let ingested = ingest_policy(doc).expect("must ingest");
        assert!(
            ingested.inconsistencies.is_empty(),
            "inconsistencies: {:?}",
            ingested.inconsistencies
        );
    }

    #[test]
    fn an_odrl_output_on_a_rule_is_named_in_a_warning_not_silently_dropped() {
        // odrl:output (ODRL 2.2: the Asset a rule's action creates, e.g.
        // `derive` -> a report) has no engine::Rule field and must not
        // affect a stateless decision -- but dropping it without a word
        // breaks this adapter's own audit contract (see `Ingested`), which
        // wrong-domain duties, extra policy-level actions and unresolvable
        // @id strings already honour with a named warning (#6).
        let doc = r#"{
          "@context": "http://www.w3.org/ns/odrl.jsonld",
          "@type": "Offer",
          "@id": "urn:uuid:output",
          "assigner": "did:web:provider.example",
          "target": "urn:asset:raw",
          "permission": [{
            "action": "derive",
            "output": "urn:asset:derived"
          }]
        }"#;
        let ingested = ingest_policy(doc).expect("must ingest");
        assert_eq!(ingested.policy.permissions.len(), 1);
        assert!(
            ingested.warnings.iter().any(|w| w.contains("odrl:output")),
            "an odrl:output must be named in a warning, not silently dropped: {:?}",
            ingested.warnings
        );
    }

    #[test]
    fn odrl_output_is_named_on_a_remedy_and_never_changes_the_policy() {
        let with = |extra: &str| {
            format!(
                r#"{{
          "@context": "http://www.w3.org/ns/odrl.jsonld",
          "@type": "Offer", "@id": "urn:uuid:out2",
          "assigner": "did:web:provider.example",
          "target": "urn:asset:raw",
          "prohibition": [{{ "action": "distribute",
            "remedy": [{{ "action": "delete"{extra} }}] }}]
        }}"#
            )
        };
        let plain = ingest_policy(&with("")).expect("ingests");
        let out = ingest_policy(&with(r#", "output": "urn:asset:x""#)).expect("ingests");
        assert!(
            out.warnings.iter().any(|w| w.contains("odrl:output")),
            "{:?}",
            out.warnings
        );
        assert_eq!(
            serde_json::to_value(&plain.policy).unwrap(),
            serde_json::to_value(&out.policy).unwrap()
        );
    }

    #[test]
    fn a_rule_level_assignee_assigner_or_relation_is_named_not_silently_dropped() {
        for (prop, value) in [
            ("assignee", "did:web:consumer.example"),
            ("assigner", "did:web:other.example"),
            ("relation", "urn:asset:rel"),
        ] {
            let doc = format!(
                r#"{{
          "@context": "http://www.w3.org/ns/odrl.jsonld",
          "@type": "Offer", "@id": "urn:uuid:party",
          "assigner": "did:web:provider.example",
          "target": "urn:asset:raw",
          "permission": [{{ "action": "use", "{prop}": "{value}" }}]
        }}"#
            );
            let ingested = ingest_policy(&doc).expect("ingests");
            assert!(
                ingested
                    .warnings
                    .iter()
                    .any(|w| w.contains(&format!("odrl:{prop}"))),
                "{prop}: {:?}",
                ingested.warnings
            );
        }
    }

    #[test]
    fn a_policy_level_assignee_and_assigner_raise_no_rule_property_warning() {
        let doc = r#"{
          "@context": "http://www.w3.org/ns/odrl.jsonld",
          "@type": "Agreement", "@id": "urn:uuid:pl",
          "assigner": "did:web:provider.example",
          "assignee": "did:web:consumer.example",
          "target": "urn:asset:raw",
          "permission": [{ "action": "use" }]
        }"#;
        let ingested = ingest_policy(doc).expect("ingests");
        assert!(
            !ingested.warnings.iter().any(|w| w.contains("rule carries")),
            "{:?}",
            ingested.warnings
        );
    }

    #[test]
    fn a_compound_rule_with_output_warns_once() {
        let doc = r#"{
          "@context": "http://www.w3.org/ns/odrl.jsonld",
          "@type": "Offer", "@id": "urn:uuid:once",
          "assigner": "did:web:provider.example",
          "target": "urn:asset:raw",
          "permission": [{ "action": ["derive", "reproduce"], "output": "urn:asset:d" }]
        }"#;
        let ingested = ingest_policy(doc).expect("ingests");
        assert_eq!(ingested.policy.permissions.len(), 2);
        let n = ingested
            .warnings
            .iter()
            .filter(|w| w.contains("odrl:output"))
            .count();
        assert_eq!(n, 1, "{:?}", ingested.warnings);
    }
}
