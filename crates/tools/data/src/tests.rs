use super::*;

fn bot() -> Principal {
    let offers = SPEC["botOffers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|offer| Offer {
            dataset: offer["dataset"].as_str().unwrap().into(),
            report_review: offer["reportReview"].as_bool().unwrap(),
        })
        .collect();
    Principal::Bot(offers)
}

/// The command the owner's host sends for each statically mapped request, per `commands`.
fn command(request: &DataRequest) -> Option<Value> {
    Some(match request {
        DataRequest::Providers => json!({"action":"listProviders"}),
        DataRequest::Datasets { after } => {
            let mut command = json!({"action":"discover","scope":{"kind":"mine"},"limit":50});
            if let Some(after) = after {
                command["after"] = json!(after);
            }
            command
        }
        DataRequest::DescribeDataset { .. } => json!({"action":"describe"}),
        DataRequest::Query { query, .. } => json!({"action":"query","query":query}),
        DataRequest::Report {
            dataset,
            release,
            after,
            limit,
        } => {
            let mut command = json!({"action":"getReport","dataset":dataset,"release":release});
            if let Some(after) = after {
                command["after"] = json!(after);
            }
            if let Some(limit) = limit {
                command["limit"] = json!(limit);
            }
            command
        }
        DataRequest::OpenReportReview {
            dataset,
            release,
            group,
        } => json!({"action":"openReportReview","dataset":dataset,"release":release,"group":group}),
        DataRequest::Put { .. } | DataRequest::Patch { .. } => {
            let mut command = serde_json::to_value(request).unwrap();
            command.as_object_mut().unwrap().remove("dataset");
            command
        }
        DataRequest::Create { .. }
        | DataRequest::Tables { .. }
        | DataRequest::DescribeTable { .. } => return None,
    })
}

#[test]
fn every_contract_vector_is_accepted_or_refused_as_marked() {
    let vectors = SPEC["vectors"].as_array().unwrap();
    assert!(vectors.len() >= 30);
    for vector in vectors {
        let principal = match vector["principal"].as_str() {
            Some("bot") => bot(),
            None => Principal::Owner,
            Some(other) => panic!("unknown principal {other}"),
        };
        let tool = vector["tool"].as_str().unwrap();
        let result = parse(tool, &vector["input"], &principal);
        let valid = vector["valid"].as_bool().unwrap();
        assert_eq!(result.is_ok(), valid, "{vector}: {result:?}");
        if let (Ok(request), Some(expected)) = (&result, vector.get("command")) {
            assert_eq!(command(request).as_ref(), Some(expected), "{vector}");
        }
    }
}

#[test]
fn advertised_schemas_are_the_contract_and_narrowed_for_bots() {
    for tool in [CATALOG, QUERY, WRITE] {
        assert_eq!(
            schema(tool, &Principal::Owner),
            SPEC["tools"][tool]["input"]
        );
    }
    let write = schema(WRITE, &bot());
    assert_eq!(
        write["properties"]["action"]["enum"],
        json!(["openReportReview"])
    );
    assert!(write["properties"].get("value").is_none());
    let query = schema(QUERY, &bot());
    assert!(query["properties"]["query"]["properties"]
        .get("where")
        .is_none());
    let catalog = schema(CATALOG, &bot());
    assert!(catalog["properties"].get("provider").is_none());
}

#[test]
fn the_contract_limits_are_the_crate_limits() {
    let limits = &SPEC["limits"];
    assert_eq!(limits["resultBytes"], json!(RESULT_BYTES));
    assert_eq!(limits["queryRows"], json!(QUERY_ROWS));
    assert_eq!(limits["selectFields"], json!(SELECT_FIELDS));
}

#[test]
fn requests_cross_the_wire_in_camel_case() {
    let request = DataRequest::Put {
        dataset: "orders".into(),
        record: "o1".into(),
        expected_revision: 2,
        schema_version: 1,
        partition: "east".into(),
        value: json!({"total":1}),
    };
    let wire = serde_json::to_value(DataCall {
        request: request.clone(),
        agent: Agent {
            kind: AgentKind::Session,
            id: "s1".into(),
        },
        call_id: "toolu_1".into(),
    })
    .unwrap();
    assert_eq!(
        wire,
        json!({"request":{"action":"put","dataset":"orders","record":"o1","expectedRevision":2,
            "schemaVersion":1,"partition":"east","value":{"total":1}},
            "agent":{"kind":"session","id":"s1"},"callId":"toolu_1"})
    );
    assert_eq!(
        serde_json::from_value::<DataRequest>(wire["request"].clone()).unwrap(),
        request
    );
}

#[test]
fn a_bot_gets_tools_only_for_what_its_offers_allow() {
    struct Never;
    #[async_trait]
    impl DataHost for Never {
        async fn call(&self, _: DataCall, _: CancellationToken) -> Result<Value, DataError> {
            Err(DataError::Unavailable)
        }
    }
    let host: Arc<dyn DataHost> = Arc::new(Never);
    let names = |principal| {
        tools(host.clone(), principal, "t".into())
            .iter()
            .map(|tool| tool.name)
            .collect::<Vec<_>>()
    };
    assert_eq!(names(Principal::Owner), [CATALOG, QUERY, WRITE]);
    assert_eq!(names(bot()), [CATALOG, QUERY, WRITE]);
    let read_only = Principal::Bot(vec![Offer {
        dataset: "weekly".into(),
        report_review: false,
    }]);
    assert_eq!(names(read_only), [CATALOG, QUERY]);
    assert!(names(Principal::Bot(vec![])).is_empty());
    let create = personal_create_tool(host, "session".into());
    assert_eq!(create.name(), CREATE);
    let input = Json::from_serde_value(
        &json!({"title":"Costs","fields":[{"id":"total","label":"Total","type":"number"}]}),
    )
    .unwrap();
    assert!(!create.is_read_only(&input));
    assert!(!create.is_concurrency_safe(&input));
    assert!(create.parse(&input, false).is_ok());
    assert!(create.parse(&input, true).is_err());
    assert_eq!(
        schema(CREATE, &Principal::Owner)["required"],
        json!(["title", "fields"])
    );
}

#[test]
fn rules_match_the_dataset() {
    let rows = permission_rows();
    let input = Json::from_serde_value(&json!({"action":"put","dataset":"orders"})).unwrap();
    assert_eq!(
        (rows.rule_content)(WRITE, &input),
        Some("orders".encode_utf16().collect())
    );
    assert_eq!((rows.rule_content)("Write", &input), None);
}

#[test]
fn personal_create_is_an_explicit_interactive_capability_only() {
    let input = json!({"title":"Expenses","fields":[{"id":"cost","label":"Cost","type":"number"}]});
    for principal in [Principal::Owner, bot()] {
        assert!(parse(CREATE, &input, &principal).is_err());
    }
    assert!(personal_create(&input, true).is_err());
    let request = personal_create(&input, false).unwrap();
    assert_eq!(request.dataset(), None);
    let mut wire = input;
    wire["action"] = json!("dataset_create");
    assert_eq!(serde_json::to_value(&request).unwrap(), wire);
    assert!(personal_create(&wire, false).is_err());
    assert!(!permission_rows().plan_safe.contains(&CREATE));
}
