//! `ingest_policy_strict`: a policy is applied as it is written, or refused. Each case below was
//! first seen to pass `ingest_policy` with a part of it missing, most of them without a warning.
#![cfg(feature = "dsp-ingest")]

use dsp_odrl_adapter::{ingest_policy, ingest_policy_strict, Known};
use engine::wire::WireActionDecl;
use engine::{evaluate_request, Behaviour, ClaimValue, DutyMode, Request, RequestConfig};
use engine::{WireDecision, WirePolicy};
use profile_interpreter::{graph::Graph, interpret};
use serde_json::{json, Value};

/// The profile of a host. A real one is kept by the host, not here.
const ACTIONS: &str = r#"
@prefix odrl: <http://www.w3.org/ns/odrl/2/> .
@prefix op: <https://example.org/actions#> .
<https://example.org/actions> a odrl:Profile .
odrl:use a odrl:Action .
odrl:read a odrl:Action ; odrl:includedIn odrl:use .
op:start a odrl:Action ; odrl:includedIn odrl:use .
op:deploy a odrl:Action ; odrl:includedIn odrl:use .
"#;
const PROFILE: &str = "https://example.org/actions";
const KIND: &str = "https://example.org/claims#kind";

/// The configuration of a host, from the profile document.
fn config() -> RequestConfig {
    let graph = Graph::from_turtle(ACTIONS.as_bytes()).unwrap();
    let read = interpret::interpret_named(
        &graph,
        None,
        DutyMode::Deny,
        Behaviour::Closed,
        interpret::Names::Iri,
    );
    RequestConfig {
        type_: "odrl:Profile".into(),
        id: read.profile.id,
        actions: read
            .profile
            .actions
            .iter()
            .map(WireActionDecl::from)
            .collect(),
        duty_mode: DutyMode::Deny,
        behaviour: Behaviour::Closed,
        party_identity_claim: None,
        agreement_assignee_claim: None,
    }
}

fn strict(doc: &str, config: &RequestConfig) -> Result<WirePolicy, String> {
    let known = Known {
        config,
        profiles: &[PROFILE],
        left_operands: &["dateTime", "recipient", KIND],
    };
    ingest_policy_strict(doc, &known).map_err(|e| e.to_string())
}

fn base() -> Value {
    json!({
        "@context": [
            "http://www.w3.org/ns/odrl.jsonld",
            { "op": "https://example.org/actions#", "claim": "https://example.org/claims#" }
        ],
        "@type": "Set",
        "uid": "urn:policy:1",
        "profile": PROFILE,
        "permission": [{
            "action": "op:start", "target": "urn:process:a",
            "constraint": [{ "leftOperand": "dateTime", "operator": "lt", "rightOperand": "2027-01-01T00:00:00Z" }]
        }],
        "prohibition": [{
            "action": "op:start",
            "constraint": [{ "leftOperand": "claim:kind", "operator": "eq", "rightOperand": "machine" }]
        }]
    })
}

fn changed(change: impl FnOnce(&mut Value)) -> String {
    let mut doc = base();
    change(&mut doc);
    doc.to_string()
}

fn rename(object: &mut Value, from: &str, to: &str) {
    let object = object.as_object_mut().unwrap();
    let value = object.remove(from).unwrap();
    object.insert(to.into(), value);
}

fn decide(policy: WirePolicy, action: &str, kind: &str) -> WireDecision {
    let claims = [("dateTime", "2026-12-29T12:00:00Z"), (KIND, kind)];
    evaluate_request(&Request {
        dataset_id: "urn:process:a".into(),
        action: action.into(),
        config: config(),
        policies: vec![policy],
        claims: claims
            .into_iter()
            .map(|(k, v)| (k.to_string(), ClaimValue::from(v)))
            .collect(),
        asset_collections: vec![],
        party_collections: vec![],
        context: None,
    })
    .decision
}

/// The profile, the policy and the engine agree on the names of actions outside ODRL.
#[test]
fn a_policy_on_a_profile_is_read_and_decided() {
    let start = format!("{PROFILE}#start");
    let policy = strict(&base().to_string(), &config()).unwrap();
    assert_eq!(policy.permissions[0].action, start);
    assert_eq!(
        decide(policy.clone(), &start, "person"),
        WireDecision::Allow
    );
    assert_eq!(
        decide(policy.clone(), &start, "machine"),
        WireDecision::Deny
    );
    let deploy = format!("{PROFILE}#deploy");
    assert_eq!(decide(policy, &deploy, "person"), WireDecision::Deny);

    // The profile's `includedIn` holds across the two namespaces.
    let all = strict(
        &changed(|d| d["permission"][0]["action"] = json!("use")),
        &config(),
    );
    for action in ["start", "deploy"] {
        let action = format!("{PROFILE}#{action}");
        assert_eq!(
            decide(all.clone().unwrap(), &action, "person"),
            WireDecision::Allow,
            "{action}"
        );
    }
}

#[test]
fn several_actions_and_targets_stay_several_rules() {
    let doc = changed(|d| {
        d["permission"][0]["action"] = json!(["op:start", "read"]);
        d["permission"][0]["target"] = json!(["urn:a", "urn:b"]);
    });
    assert_eq!(strict(&doc, &config()).unwrap().permissions.len(), 4);
}

/// What `ingest_policy` drops or guesses, `ingest_policy_strict` refuses, and says where.
#[test]
fn what_would_be_lost_is_refused() {
    type Case = (&'static str, &'static str, fn(&mut Value));
    let cases: &[Case] = &[
        ("a prohibition under a wrong name", "prohibitions", |d| {
            rename(d, "prohibition", "prohibitions")
        }),
        ("a condition under a wrong name", "constraints", |d| {
            rename(&mut d["permission"][0], "constraint", "constraints")
        }),
        ("a property of somebody else", "op:mandate", |d| {
            d["permission"][0]["https://example.org/op:mandate"] = json!("yes")
        }),
        ("a null", "prohibition", |d| d["prohibition"] = Value::Null),
        ("a unit", "unit", |d| {
            d["permission"][0]["constraint"][0]["unit"] = json!("urn:eur")
        }),
        ("the person of a rule", "assignee", |d| {
            d["permission"][0]["assignee"] = json!("urn:bob")
        }),
        ("a part of an asset", "target", |d| {
            d["permission"][0]["target"] = json!({ "@type": "AssetCollection", "source": "urn:docs",
                "refinement": [{ "leftOperand": "dateTime", "operator": "lt", "rightOperand": "2027-01-01" }] })
        }),
        ("a condition beside a group of them", "leftOperand", |d| {
            d["permission"][0]["constraint"][0]["or"] =
                json!([{ "leftOperand": "recipient", "operator": "eq", "rightOperand": "x" }])
        }),
        ("a group without a condition", "or", |d| {
            d["permission"][0]["constraint"][0]["or"] = json!([])
        }),
        ("a permission on an empty list of assets", "target", |d| {
            d["permission"][0]["target"] = json!([])
        }),
        ("an empty list of conditions", "constraint", |d| {
            d["permission"][0]["constraint"] = json!([[]])
        }),
        ("an empty refinement", "refinement", |d| {
            d["permission"][0]["action"] =
                json!({ "rdf:value": { "@id": "op:start" }, "refinement": [] })
        }),
        ("two names", "urn:policy:1", |d| {
            d["@id"] = json!("urn:policy:2")
        }),
        ("a value with a comma", "comma", |d| {
            d["permission"][0]["constraint"][0] = json!({ "leftOperand": "recipient", "operator": "isAnyOf", "rightOperand": ["a,b", "c"] })
        }),
        ("several values to compare with one", "rightOperand", |d| {
            d["prohibition"][0]["constraint"][0]["rightOperand"] = json!(["machine", "agent"])
        }),
        ("a date that isn't one", "tomorrow", |d| {
            d["permission"][0]["constraint"][0]["rightOperand"] = json!("tomorrow")
        }),
        ("an order that isn't checked", "andSequence", |d| {
            let one = d["permission"][0]["constraint"].clone();
            d["permission"][0]["constraint"] = json!([{ "andSequence": one }])
        }),
        ("a hierarchy that isn't followed", "isPartOf", |d| {
            d["prohibition"][0]["constraint"][0]["operator"] = json!("isPartOf")
        }),
        ("a parent that isn't there", "inheritFrom", |d| {
            d["inheritFrom"] = json!("urn:policy:0")
        }),
        ("a way to settle conflicts of its own", "conflict", |d| {
            d["conflict"] = json!("urn:mine")
        }),
        ("a duty of a prohibition", "duty", |d| {
            d["prohibition"][0]["duty"] = json!([{ "action": "read" }])
        }),
        ("another profile", "urn:other", |d| {
            d["profile"] = json!("urn:other")
        }),
        ("an action that nobody declares", "op:retry", |d| {
            d["permission"][0]["action"] = json!("https://example.org/op:retry")
        }),
        ("an action without its namespace", "start", |d| {
            d["permission"][0]["action"] = json!("start")
        }),
        ("a fact that the host doesn't give", "spatial", |d| {
            d["prohibition"][0]["constraint"][0]["leftOperand"] = json!("spatial")
        }),
        ("a request, which grants nothing", "Request", |d| {
            d["@type"] = json!("Request")
        }),
        (
            "a message around the policy",
            "policy",
            |d| *d = json!({ "@context": "http://www.w3.org/ns/odrl.jsonld", "hasPolicy": base() }),
        ),
    ];
    let config = config();
    let mut wrong = Vec::new();
    for (what, named, change) in cases {
        match strict(&changed(change), &config) {
            Ok(_) => wrong.push(format!("{what}: accepted")),
            Err(why) if !why.contains(named) => wrong.push(format!("{what}: {why}")),
            Err(_) => {}
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// JSON readers keep the last of two equal keys: the prohibition would vanish.
#[test]
fn a_key_written_twice_is_refused() {
    let doc = base().to_string();
    let twice = format!("{}, \"prohibition\": [] }}", &doc[..doc.len() - 1]);
    assert_eq!(ingest_policy(&twice).unwrap().policy.prohibitions, []);
    let why = strict(&twice, &config()).unwrap_err();
    assert!(why.contains("prohibition"), "{why}");
}

/// The engine reads an assignee only when it is told which claim says who asks.
#[test]
fn an_assignee_is_accepted_only_where_it_counts() {
    let to_bob = |kind: &str| {
        changed(|d| {
            d["@type"] = json!(kind);
            d["assignee"] = json!("urn:bob");
        })
    };
    let off = config();
    assert!(strict(&to_bob("Set"), &off)
        .unwrap_err()
        .contains("assignee"));
    let on = RequestConfig {
        party_identity_claim: Some("sub".into()),
        ..config()
    };
    let read = strict(&to_bob("Set"), &on).unwrap();
    assert_eq!(read.assignee.as_deref(), Some("urn:bob"));
    // The engine never reads the one of an Offer.
    assert!(strict(&to_bob("Offer"), &on).is_err());
    let agreements = RequestConfig {
        agreement_assignee_claim: Some("sub".into()),
        ..config()
    };
    assert!(strict(&to_bob("Agreement"), &agreements).is_ok());
    assert!(strict(&to_bob("Set"), &agreements).is_err());
}

/// Every problem at once, for who writes the policy.
#[test]
fn all_the_reasons_are_given() {
    let why = strict(
        &changed(|d| {
            rename(d, "prohibition", "prohibitions");
            d["permission"][0]["action"] = json!("https://example.org/op:retry");
        }),
        &config(),
    )
    .unwrap_err();
    assert!(
        why.contains("prohibitions") && why.contains("op:retry"),
        "{why}"
    );
}
