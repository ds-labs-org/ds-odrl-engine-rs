//! Reads a policy as it is written, or refuses it.
//!
//! [`crate::ingest_policy`] is made to look at any policy: it says in warnings some of what it had
//! to drop, and nothing of a property that it doesn't know. A host that *enforces* a policy can't
//! work with that: a condition that is lost allows more, and so does a lost prohibition. Here
//! anything that the engine would not take into account is an error.

use std::collections::BTreeSet;
use std::fmt;

use engine::wire::{RequestConfig, WirePolicy};
use engine::{ClaimValue, Claims, Constraint, Operator, MAX_CONSEQUENCE_DEPTH};
use serde::de::{Deserialize, Deserializer, Error as _, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};

use crate::ingest::{
    as_string, compact, operator_from, policy_from, push_down_policy_level_target, RDF_VALUE,
};
use crate::jsonld::{expand, expand_compound_rules, Expanded, Node, ODRL_NS};

/// What the host can judge. A name is as this crate reads it: without its namespace when it is
/// ODRL's (`dateTime`), whole otherwise (`https://example.org/claims#role`).
#[derive(Debug, Clone, Copy)]
pub struct Known<'a> {
    /// The configuration that the policy will be evaluated with: its actions, and whether the
    /// engine looks at an assignee.
    pub config: &'a RequestConfig,
    /// The profiles that this configuration comes from.
    pub profiles: &'a [&'a str],
    /// The facts that the host gives **in every request**. One that is missing makes a condition
    /// fail, and so undoes a prohibition.
    pub left_operands: &'a [&'a str],
}

/// Why a policy can't be applied as it is written: every reason, with its place in the policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused(pub Vec<String>);

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.join("; "))
    }
}

impl std::error::Error for Refused {}

/// Reads one ODRL policy, a `Set`, an `Offer` or an `Agreement`, which has to be the document
/// itself and not a part of a message.
///
/// Two things stay with the host: evaluating with `Behaviour::Closed`, since a policy without a
/// permission allows everything otherwise, and saying who may write a policy.
pub fn ingest_policy_strict(json: &str, known: &Known<'_>) -> Result<WirePolicy, Refused> {
    let one = |why: String| Refused(vec![why]);
    let Unrepeated(doc) = serde_json::from_str(json).map_err(|e| one(e.to_string()))?;
    let expansion = expand(&doc).map_err(|e| one(e.to_string()))?;
    let mut reasons = expansion.dropped;
    reasons.extend(expansion.warnings);
    let mut policy = expansion.node;

    let mut reader = Reader { known, reasons };
    reader.policy(&policy);
    if !reader.reasons.is_empty() {
        return Err(Refused(reader.reasons));
    }

    // Neither changes a decision, and `policy_from` warns when one is missing.
    policy.id.get_or_insert_default();
    let assigner = format!("{ODRL_NS}assigner");
    if policy.get(&assigner).is_empty() {
        policy.push(assigner, vec![Expanded::Literal(String::new())]);
    }
    // Checked above, and `policy_from` warns that it doesn't load it.
    policy
        .props
        .retain(|(p, _)| *p != format!("{ODRL_NS}profile"));

    push_down_policy_level_target(&mut policy);
    // It says which rules it split, which loses nothing.
    expand_compound_rules(&mut policy, &mut Vec::new());
    let mut warnings = Vec::new();
    let read = policy_from(&policy, &mut warnings).map_err(|e| one(e.to_string()))?;
    // Nothing should be left to warn of. If this crate learns to, it is a reason to refuse.
    if warnings.is_empty() {
        Ok(read)
    } else {
        Err(Refused(warnings))
    }
}

struct Reader<'a> {
    known: &'a Known<'a>,
    reasons: Vec<String>,
}

fn odrl<'n>(node: &'n Node, local: &str) -> &'n [Expanded] {
    node.get(&format!("{ODRL_NS}{local}"))
}

impl Reader<'_> {
    fn refuse(&mut self, at: &str, why: impl fmt::Display) {
        self.reasons.push(format!("{at}: {why}"));
    }

    /// Every property of `node` is one of `properties`, and its types are among `types`.
    fn only(&mut self, at: &str, node: &Node, types: &[&str], properties: &[&str]) {
        for (property, _) in &node.props {
            let name = compact(property);
            let is_ours = property.starts_with(ODRL_NS) || property == RDF_VALUE;
            if !is_ours || !properties.contains(&name.as_str()) {
                self.refuse(at, format!("{name} isn't taken into account here"));
            }
        }
        for ty in &node.types {
            let name = compact(ty);
            if !ty.starts_with(ODRL_NS) || !types.contains(&name.as_str()) {
                self.refuse(at, format!("{name} isn't expected here"));
            }
        }
    }

    /// The values of `property`, each of them a plain name.
    fn names(&mut self, at: &str, node: &Node, property: &str) -> Vec<String> {
        let values: Vec<_> = odrl(node, property).iter().map(as_string).collect();
        if values.iter().any(Option::is_none) {
            self.refuse(
                at,
                format!("{property} has to be a name, not a description"),
            );
        }
        values.into_iter().flatten().collect()
    }

    fn one_name(&mut self, at: &str, node: &Node, property: &str) -> Option<String> {
        let mut names = self.names(at, node, property);
        if names.len() > 1 {
            self.refuse(at, format!("more than one {property}"));
        }
        names.pop()
    }

    fn policy(&mut self, policy: &Node) {
        let at = "policy";
        let kinds = ["Set", "Offer", "Agreement", "Policy"];
        let properties = [
            "permission",
            "prohibition",
            "obligation",
            "target",
            "action",
            "assigner",
            "assignee",
            "conflict",
            "profile",
        ];
        self.only(at, policy, &kinds, &properties);
        if policy.types.len() != 1 {
            self.refuse(at, "one type is needed: Set, Offer or Agreement");
        }
        self.names(at, policy, "target");
        self.one_name(at, policy, "assigner");
        if self.one_name(at, policy, "assignee").is_some() && !self.assignee_counts(policy) {
            self.refuse(at, "the engine wouldn't look at its assignee");
        }
        if let Some(term) = self.one_name(at, policy, "conflict") {
            if !["perm", "prohibit", "invalid"].contains(&compact(&term).as_str()) {
                self.refuse(at, format!("conflict {term} is not one of ODRL's"));
            }
        }
        for profile in self.names(at, policy, "profile") {
            if !self.known.profiles.contains(&profile.as_str()) {
                self.refuse(at, format!("the profile {profile} isn't known"));
            }
        }
        if let Some(action) = self.one_name(at, policy, "action") {
            self.known_action(at, &action);
        }
        for (position, class) in [
            ("permission", "Permission"),
            ("prohibition", "Prohibition"),
            ("obligation", "Duty"),
        ] {
            self.rules(at, policy, position, class, 0);
        }
    }

    /// As in `engine::wire::party_role_mismatch`.
    fn assignee_counts(&self, policy: &Node) -> bool {
        let is = |kind: &str| policy.types.iter().any(|t| compact(t) == kind);
        let config = self.known.config;
        !is("Offer")
            && (config.party_identity_claim.is_some()
                || (is("Agreement") && config.agreement_assignee_claim.is_some()))
    }

    fn rules(&mut self, at: &str, parent: &Node, position: &str, class: &str, depth: usize) {
        for (i, value) in odrl(parent, position).iter().enumerate() {
            let at = format!("{at}.{position}[{i}]");
            match value {
                Expanded::Node(rule) => self.rule(&at, rule, position, class, depth),
                _ => self.refuse(&at, "only a reference, to a rule that isn't here"),
            }
        }
    }

    /// `depth` counts the consequences above this rule.
    fn rule(&mut self, at: &str, rule: &Node, position: &str, class: &str, depth: usize) {
        let nested = match class {
            "Permission" => "duty",
            "Prohibition" => "remedy",
            _ => "consequence",
        };
        self.only(
            at,
            rule,
            &[class],
            &["action", "target", "constraint", nested],
        );
        let targets = self.names(at, rule, "target").len();
        let actions = odrl(rule, "action");
        if position == "consequence" && (targets > 1 || actions.len() > 1) {
            self.refuse(at, "a consequence is one action on one target");
        }
        for action in actions {
            self.action(at, action);
        }
        for (i, constraint) in odrl(rule, "constraint").iter().enumerate() {
            self.constraint(&format!("{at}.constraint[{i}]"), constraint);
        }
        if nested == "consequence" {
            if odrl(rule, nested).len() > 1 {
                self.refuse(at, "more than one consequence");
            }
            if !odrl(rule, nested).is_empty() && depth + 1 >= MAX_CONSEQUENCE_DEPTH {
                self.refuse(at, "too many consequences, one after the other");
                return;
            }
            self.rules(at, rule, nested, "Duty", depth + 1);
        } else {
            self.rules(at, rule, nested, "Duty", 0);
        }
    }

    fn known_action(&mut self, at: &str, action: &str) {
        let action = compact(action);
        if !self.known.config.actions.iter().any(|a| a.id == action) {
            self.refuse(at, format!("no profile declares the action {action}"));
        }
    }

    fn action(&mut self, at: &str, action: &Expanded) {
        if let Some(name) = as_string(action) {
            return self.known_action(at, &name);
        }
        let Expanded::Node(action) = action else {
            return;
        };
        self.only(at, action, &["Action"], &[RDF_VALUE, "refinement"]);
        match (action.get(RDF_VALUE), &action.id) {
            ([], Some(name)) => self.known_action(at, name),
            ([value], None) => match as_string(value) {
                Some(name) => self.known_action(at, &name),
                None => self.refuse(at, "an action without a name"),
            },
            _ => self.refuse(at, "an action has one name"),
        }
        for (i, refinement) in odrl(action, "refinement").iter().enumerate() {
            self.constraint(&format!("{at}.action.refinement[{i}]"), refinement);
        }
    }

    fn constraint(&mut self, at: &str, constraint: &Expanded) {
        let Expanded::Node(constraint) = constraint else {
            return self.refuse(at, "only a reference, to a constraint that isn't here");
        };
        let groups = ["and", "or", "xone"];
        if let Some(group) = groups.iter().find(|g| !odrl(constraint, g).is_empty()) {
            // Beside a group, the engine looks at nothing else.
            self.only(at, constraint, &["LogicalConstraint"], &[group]);
            for (i, part) in odrl(constraint, group).iter().enumerate() {
                self.constraint(&format!("{at}.{group}[{i}]"), part);
            }
            return;
        }
        let parts = ["leftOperand", "operator", "rightOperand"];
        self.only(at, constraint, &["Constraint"], &parts);
        let left = self.one_name(at, constraint, "leftOperand");
        let operator = self.one_name(at, constraint, "operator");
        let right = self.names(at, constraint, "rightOperand");
        let (Some(left), Some(operator)) = (left, operator) else {
            return self.refuse(at, "a leftOperand and an operator are needed");
        };
        let left = compact(&left);
        if !self.known.left_operands.contains(&left.as_str()) {
            self.refuse(at, format!("nobody gives the fact {left}"));
        }
        match operator_from(&operator) {
            Ok(operator) => self.right(at, operator, &right),
            Err(_) => self.refuse(
                at,
                format!("the operator {} isn't known", compact(&operator)),
            ),
        }
    }

    fn right(&mut self, at: &str, operator: Operator, right: &[String]) {
        match operator {
            // The engine takes it as `isAnyOf`: what is inside a value doesn't count.
            Operator::IsPartOf => self.refuse(at, "isPartOf isn't followed: use isAnyOf"),
            // One text for the engine, cut at the commas.
            Operator::IsAnyOf | Operator::IsAllOf | Operator::IsNoneOf => {
                if right.is_empty() {
                    self.refuse(at, "a rightOperand is needed");
                }
                if right
                    .iter()
                    .any(|v| v.is_empty() || v.contains(',') || v.trim() != v)
                {
                    self.refuse(at, "a value is empty, or has a comma or a space around it");
                }
            }
            Operator::Eq | Operator::Neq => {
                if right.len() != 1 {
                    self.refuse(at, "one rightOperand is needed: use isAnyOf for several");
                }
            }
            Operator::Lt | Operator::Lteq | Operator::Gt | Operator::Gteq => match right {
                [value] if comparable(value) => {}
                _ => self.refuse(at, format!("not a date or a number: {}", right.join(", "))),
            },
        }
    }
}

/// Whether the engine can put `value` in an order: it is then as great as itself. What it can't
/// compare never meets a condition, and so undoes a prohibition.
fn comparable(value: &str) -> bool {
    let claims: Claims = [("it".to_string(), ClaimValue::from(value))].into();
    Constraint::new("it", Operator::Lteq, value).evaluate(&claims)
}

/// A JSON document where no object has the same key twice: `serde_json` keeps the last one, and
/// what the first one said is lost.
struct Unrepeated(Value);

impl<'de> Deserialize<'de> for Unrepeated {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(UnrepeatedVisitor).map(Self)
    }
}

struct UnrepeatedVisitor;

impl<'de> Visitor<'de> for UnrepeatedVisitor {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JSON")
    }
    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_f64<E>(self, v: f64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_str<E>(self, v: &str) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut items = Vec::new();
        while let Some(Unrepeated(item)) = seq.next_element()? {
            items.push(item);
        }
        Ok(items.into())
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let (mut object, mut seen) = (Map::new(), BTreeSet::new());
        while let Some(key) = map.next_key::<String>()? {
            if !seen.insert(key.clone()) {
                return Err(A::Error::custom(format!("{key:?} is written twice")));
            }
            let Unrepeated(value) = map.next_value()?;
            object.insert(key, value);
        }
        Ok(object.into())
    }
}
