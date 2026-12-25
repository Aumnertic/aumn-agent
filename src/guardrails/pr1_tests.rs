use std::collections::BTreeMap;
use std::net::IpAddr;

use super::*;

#[test]
fn cedar_default_deny_and_forbid_overrides_permit() {
    let dsl = r#"
        @id("allow-team-read")
        @advice("Team members may read workspace files")
        permit(
            principal in Aumn::Team::"engineering",
            action == Action::"fs.read",
            resource in Aumn::Folder::"repo"
        ) when {
            resource.classification != "secret"
        };

        @id("forbid-suspended-principal")
        @advice("Suspended agents cannot perform any action")
        forbid(
            principal,
            action,
            resource
        ) when {
            principal has suspended && principal.suspended == true
        };
    "#;

    let policies = CedarParser::parse_policy_set(dsl).expect("policy set should parse");
    let mut store = EntityHierarchyStore::new();

    let team = EntityUid::parse(r#"Aumn::Team::"engineering""#).unwrap();
    let agent_ok = EntityUid::parse(r#"Aumn::Agent::"coder-1""#).unwrap();
    let agent_suspended = EntityUid::parse(r#"Aumn::Agent::"coder-2""#).unwrap();
    let folder = EntityUid::parse(r#"Aumn::Folder::"repo""#).unwrap();
    let readme = EntityUid::parse(r#"Aumn::File::"README.md""#).unwrap();
    let env_file = EntityUid::parse(r#"Aumn::File::".env""#).unwrap();
    let read_action = EntityUid::parse(r#"Action::"fs.read""#).unwrap();

    store
        .insert(
            EntityNode::new(agent_ok.clone())
                .with_parent(team.clone())
                .with_attr("suspended", AttrValue::Bool(false)),
        )
        .unwrap();
    store
        .insert(
            EntityNode::new(agent_suspended.clone())
                .with_parent(team)
                .with_attr("suspended", AttrValue::Bool(true)),
        )
        .unwrap();
    store
        .insert(
            EntityNode::new(readme.clone())
                .with_parent(folder.clone())
                .with_attr("classification", AttrValue::String("public".to_string())),
        )
        .unwrap();
    store
        .insert(
            EntityNode::new(env_file.clone())
                .with_parent(folder)
                .with_attr("classification", AttrValue::String("secret".to_string())),
        )
        .unwrap();

    let authorizer = CedarAuthorizer::default();

    let res1 = authorizer.is_authorized(
        &AuthzRequest::new(agent_ok.clone(), read_action.clone(), readme.clone()),
        &policies,
        &store,
    );
    assert!(res1.is_allowed());
    assert_eq!(
        res1.determining_policies,
        vec![PolicyId::new("allow-team-read")]
    );

    let res2 = authorizer.is_authorized(
        &AuthzRequest::new(agent_ok, read_action.clone(), env_file),
        &policies,
        &store,
    );
    assert!(!res2.is_allowed());
    assert!(res2.determining_policies.is_empty());

    let res3 = authorizer.is_authorized(
        &AuthzRequest::new(agent_suspended, read_action, readme),
        &policies,
        &store,
    );
    assert!(!res3.is_allowed());
    assert_eq!(
        res3.matched_forbids,
        vec![PolicyId::new("forbid-suspended-principal")]
    );
}

#[test]
fn cedar_extensions_ip_decimal_like_and_templates() {
    let dsl = r#"
        @id("tpl-scoped-egress")
        permit(
            principal == ?principal,
            action == Action::"http.request",
            resource == ?resource
        ) when {
            context.url like "https://api.github.com/*" &&
            context.cost.lessThanOrEqual(decimal("5.2500")) &&
            !context.client_ip.isInRange("10.0.0.0/8")
        };
    "#;

    let mut policies = CedarParser::parse_policy_set(dsl).expect("template must parse");
    assert_eq!(policies.templates().count(), 1);

    let agent = EntityUid::from_parts("Aumn::Agent", "worker").unwrap();
    let endpoint = EntityUid::from_parts("HttpEndpoint", "api.github.com").unwrap();
    let action = EntityUid::from_parts("Action", "http.request").unwrap();

    let mut bindings = BTreeMap::new();
    bindings.insert(SlotId::Principal, agent.clone());
    bindings.insert(SlotId::Resource, endpoint.clone());
    policies
        .link_template(
            PolicyId::new("linked-github-egress"),
            PolicyId::new("tpl-scoped-egress"),
            bindings,
        )
        .unwrap();

    let store = EntityHierarchyStore::new();
    let authorizer = CedarAuthorizer::default();

    let ok_req = AuthzRequest::new(agent.clone(), action.clone(), endpoint.clone())
        .with_context_attr(
            "url",
            AttrValue::String("https://api.github.com/repos/Aumnertic/aumn-agent".to_string()),
        )
        .with_context_attr(
            "cost",
            AttrValue::Decimal(FixedDecimal::parse("1.50").unwrap()),
        )
        .with_context_attr(
            "client_ip",
            AttrValue::IpAddr("93.184.216.34".parse::<IpAddr>().unwrap()),
        );
    assert!(
        authorizer
            .is_authorized(&ok_req, &policies, &store)
            .is_allowed()
    );

    let private_ip_req = AuthzRequest::new(agent, action, endpoint)
        .with_context_attr(
            "url",
            AttrValue::String("https://api.github.com/repos".to_string()),
        )
        .with_context_attr(
            "cost",
            AttrValue::Decimal(FixedDecimal::parse("1.50").unwrap()),
        )
        .with_context_attr(
            "client_ip",
            AttrValue::IpAddr("10.42.0.9".parse::<IpAddr>().unwrap()),
        );
    assert!(
        !authorizer
            .is_authorized(&private_ip_req, &policies, &store)
            .is_allowed()
    );
}

#[test]
fn entity_hierarchy_rejects_cycles_and_loads_json() {
    let mut store = EntityHierarchyStore::new();
    let json = r#"[
        {
            "uid": { "type": "Aumn::Group", "id": "parent" },
            "attrs": { "tier": 2 },
            "parents": [{ "type": "Aumn::Group", "id": "child" }]
        },
        {
            "uid": { "type": "Aumn::Group", "id": "child" },
            "attrs": { "tier": 1 },
            "parents": []
        }
    ]"#;
    assert_eq!(store.load_from_json_array(json).unwrap(), 2);

    let parent = EntityUid::from_parts("Aumn::Group", "parent").unwrap();
    let child = EntityUid::from_parts("Aumn::Group", "child").unwrap();
    assert!(store.is_in_hierarchy(&parent, &child));

    let cyclic = EntityNode::new(child).with_parent(parent);
    assert!(matches!(
        store.upsert(cyclic),
        Err(EntityError::HierarchyCycle { .. })
    ));
}

#[test]
fn ssrf_guard_and_capability_gate_block_imds_and_obfuscated_ips() {
    let guard = SsrfGuard::default();

    assert!(
        guard
            .validate_url("https://api.openai.com/v1/responses")
            .is_ok()
    );
    assert!(
        guard
            .validate_url("http://169.254.169.254/latest/meta-data/iam/")
            .is_err()
    );
    assert!(
        guard
            .validate_url("http://metadata.google.internal/computeMetadata/v1/")
            .is_err()
    );
    assert!(guard.validate_url("http://[fd00:ec2::254]/latest/").is_err());
    assert!(guard.validate_url("http://0177.0.0.1:8080/admin").is_err());
    assert!(guard.validate_url("http://0x7f000001/secret").is_err());
    assert!(guard.validate_url("http://2130706433/").is_err());
    assert!(
        guard
            .validate_url("http://[::ffff:169.254.169.254]/latest")
            .is_err()
    );
    assert!(
        guard
            .validate_url("http://10-0-0-1.nip.io/internal")
            .is_err()
    );
    assert!(guard.validate_url("file:///etc/passwd").is_err());

    let mut gate = CapabilityPolicyGate::with_baseline();
    gate.load_policy_dsl(
        r#"
        @id("allow-workspace-http")
        permit(principal, action == Action::"http.request", resource);
        "#,
    )
    .unwrap();
    let agent = EntityUid::from_parts("Aumn::Agent", "main").unwrap();
    let ok = gate
        .authorize_http_egress(
            agent.clone(),
            "https://crates.io/api/v1/crates",
            BTreeMap::new(),
        )
        .unwrap();
    assert_eq!(ok.verdict, SecurityVerdict::Allow);
    assert!(
        gate.authorize_http_egress(
            agent,
            "http://169.254.169.254/latest/meta-data",
            BTreeMap::new()
        )
        .is_err()
    );
}
