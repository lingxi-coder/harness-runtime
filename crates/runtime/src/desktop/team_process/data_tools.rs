use super::interaction::ChildInteraction;
use super::list_tools::{done, StepSource, MAX_OPERATION_JSON};
use super::{protocol, TeamOperationTool, TeamProcessError};
use lingxi_core::types::utf16_json::Utf16JsonProjection as Json;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::{Arc, OnceLock};
use tool_api::tool_trait::*;
use tool_data::{DataCall, DataError, DataHost, DataRequest, Offer, Principal};

pub(super) const HANDOFF: &str = "TeamDataHandoff";

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct TeamDatasetOffer {
    pub dataset: String,
    pub version: u64,
    pub write: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub report_review: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub handoff_targets: Vec<String>,
}

pub(super) fn validate_offers(offers: &[TeamDatasetOffer]) -> Result<(), TeamProcessError> {
    let mut ids = BTreeSet::new();
    if offers.len() > 32
        || !offers.iter().all(|offer| {
            protocol::valid_id(&offer.dataset)
                && offer.version > 0
                && (!offer.report_review || offer.write)
                && offer.handoff_targets.len() <= 8
                && offer
                    .handoff_targets
                    .iter()
                    .all(|id| protocol::valid_id(id))
                && ids.insert(offer.dataset.as_str())
        })
    {
        return Err(TeamProcessError::Protocol);
    }
    Ok(())
}

/// The dataset a host operation names. The wire carries teamsApi's Bot data operations:
/// `data_read` is `getReport`, `data_write` is `openReportReview`.
pub(super) fn request_dataset(tool: TeamOperationTool, args: &Value) -> Option<&str> {
    if serde_json::to_vec(args).ok()?.len() > MAX_OPERATION_JSON {
        return None;
    }
    let action = args.get("action")?.as_str()?;
    let id = match (tool, action) {
        (TeamOperationTool::DataHandoff, "handoff") => &args["reference"]["dataset"],
        (TeamOperationTool::DataRead, "getReport")
        | (TeamOperationTool::DataWrite, "openReportReview") => &args["dataset"],
        _ => return None,
    }
    .as_str()?;
    protocol::valid_id(id).then_some(id)
}

pub(super) struct TeamDataTools {
    pub bridge: Arc<ChildInteraction>,
    pub offers: Vec<TeamDatasetOffer>,
    pub task_id: String,
    pub source: OnceLock<StepSource>,
}

impl TeamDataTools {
    pub(super) fn can_handoff(&self) -> bool {
        self.offers
            .iter()
            .any(|offer| !offer.handoff_targets.is_empty())
    }

    fn principal(&self) -> Principal {
        Principal::Bot(
            self.offers
                .iter()
                .map(|offer| Offer {
                    dataset: offer.dataset.clone(),
                    report_review: offer.write && offer.report_review,
                })
                .collect(),
        )
    }

    /// The model-facing tools, in registration order.
    pub(super) fn names(self: &Arc<Self>) -> Vec<String> {
        let mut names: Vec<String> =
            tool_data::tools(self.clone(), self.principal(), self.task_id.clone())
                .iter()
                .map(|tool| tool.name().to_owned())
                .collect();
        if self.can_handoff() {
            names.push(HANDOFF.to_owned());
        }
        names
    }

    async fn operate(
        &self,
        kind: TeamOperationTool,
        step: Option<String>,
        args: Value,
    ) -> Result<Value, DataError> {
        match self.bridge.operate(kind, step, None, args).await {
            Ok(outcome) if outcome.succeeded => Ok(outcome.result),
            Ok(outcome) => Err(DataError::Refused {
                code: outcome.result["error"]
                    .as_str()
                    .unwrap_or("DATA_UNAVAILABLE")
                    .to_owned(),
                message: None,
            }),
            // A write that may have reached the host waits for its recorded outcome: the
            // process is stopped and continued with it, and the write is never repeated.
            Err(_) if kind == TeamOperationTool::DataWrite => std::future::pending().await,
            Err(_) => Err(DataError::Unavailable),
        }
    }
}

/// A Team worker's data host: the offers answer the catalog; reports and review cases go to
/// the Team host, which checks the Bot's scope again and calls teamsApi.
#[async_trait::async_trait]
impl DataHost for TeamDataTools {
    async fn call(
        &self,
        call: DataCall,
        _: tokio_util::sync::CancellationToken,
    ) -> Result<Value, DataError> {
        let offer = |dataset: &str| self.offers.iter().find(|offer| offer.dataset == dataset);
        match call.request {
            DataRequest::Datasets { .. } => {
                Ok(json!({"datasets": self.offers.iter().map(|offer| json!({
                "dataset": offer.dataset, "kind": "report",
                "reportReview": offer.write && offer.report_review,
            })).collect::<Vec<_>>()}))
            }
            DataRequest::DescribeDataset { dataset } => match offer(&dataset) {
                Some(offer) => Ok(json!({"dataset": offer.dataset, "kind": "report",
                    "reportReview": offer.write && offer.report_review,
                    "read": "DataQuery with release null for the latest report"})),
                None => Err(refused()),
            },
            DataRequest::Report {
                dataset,
                release,
                after,
                limit,
            } => {
                let mut args = json!({"action":"getReport","dataset":dataset,"release":release});
                if let Some(after) = after {
                    args["after"] = json!(after);
                }
                if let Some(limit) = limit {
                    args["limit"] = json!(limit);
                }
                self.operate(TeamOperationTool::DataRead, None, args).await
            }
            DataRequest::OpenReportReview {
                dataset,
                release,
                group,
            } => {
                let step = match self.source.get() {
                    Some(source) => {
                        source
                            .durable_step(&self.bridge, &self.task_id, &call.call_id)
                            .await
                    }
                    None => None,
                }
                .ok_or(DataError::Unavailable)?;
                let args = json!({"action":"openReportReview","dataset":dataset,
                    "release":release,"group":group});
                self.operate(TeamOperationTool::DataWrite, Some(step), args)
                    .await
            }
            _ => Err(refused()),
        }
    }
}

fn refused() -> DataError {
    DataError::Refused {
        code: "DATA_ACCESS_REQUIRED".into(),
        message: None,
    }
}

/// The host's check of one worker request against this run's offers.
pub(super) fn permitted(
    offers: &[TeamDatasetOffer],
    kind: TeamOperationTool,
    args: &Value,
) -> bool {
    let Some(dataset) = request_dataset(kind, args) else {
        return false;
    };
    offers.iter().any(|offer| {
        offer.dataset == dataset
            && match kind {
                TeamOperationTool::DataRead => true,
                TeamOperationTool::DataWrite => offer.write && offer.report_review,
                TeamOperationTool::DataHandoff => args["sharedBotId"]
                    .as_str()
                    .is_some_and(|id| offer.handoff_targets.iter().any(|target| target == id)),
                _ => false,
            }
    })
}

struct HandoffTool {
    tools: Arc<TeamDataTools>,
    schema: Json,
}

pub(super) fn register(registry: &mut tool_api::ToolRegistry, tools: Arc<TeamDataTools>) {
    for tool in tool_data::tools(tools.clone(), tools.principal(), tools.task_id.clone()) {
        registry.register_builtin(tool);
    }
    if tools.can_handoff() {
        let reference = json!({"type":"object","properties":{"dataset":{"type":"string"},"record":{"type":"string"},
          "revision":{"type":"integer","minimum":1},"schemaVersion":{"type":"integer","minimum":1}},
          "required":["dataset","record","revision","schemaVersion"],"additionalProperties":false});
        let handoff = json!({"type":"object","properties":{"action":{"enum":["handoff"]},
            "sharedBotId":{"type":"string"},"reference":reference},
            "required":["action","sharedBotId","reference"],"additionalProperties":false});
        registry.register_builtin(Arc::new(HandoffTool {
            tools,
            schema: generated_builtin_schema(&handoff),
        }));
    }
}

#[cfg(test)]
mod report_tests {
    use super::*;

    #[test]
    fn opening_a_report_case_requires_the_named_grant() {
        let mut offer = TeamDatasetOffer {
            dataset: "orders".into(),
            version: 3,
            write: true,
            report_review: false,
            handoff_targets: vec![],
        };
        let request =
            json!({"action":"openReportReview","dataset":"orders","release":"r","group":"Monday"});
        assert!(!permitted(
            std::slice::from_ref(&offer),
            TeamOperationTool::DataWrite,
            &request
        ));
        offer.report_review = true;
        assert!(permitted(
            std::slice::from_ref(&offer),
            TeamOperationTool::DataWrite,
            &request
        ));
        offer.write = false;
        assert!(validate_offers(&[offer]).is_err());
    }
}

#[async_trait::async_trait]
impl Tool for HandoffTool {
    fn name(&self) -> &str {
        HANDOFF
    }
    fn input_schema(&self) -> &Json {
        &self.schema
    }
    fn input_repair_metadata(&self) -> ToolInputRepairMetadata {
        ToolInputRepairMetadata::Known {
            schema: ToolInputRepairSchema::Advertised,
            schema_provenance: ToolInputSchemaProvenance::GeneratedBuiltin,
            exempt_top_level_keys: None,
        }
    }
    fn is_enabled(&self, _: &ToolStaticContext) -> bool {
        true
    }
    fn max_result_size_chars(&self) -> usize {
        MAX_OPERATION_JSON
    }
    fn is_concurrency_safe(&self, _: &Json) -> bool {
        false
    }
    fn is_read_only(&self, _: &Json) -> bool {
        false
    }

    async fn description(&self, _: &Json, _: &DescriptionOptions) -> String {
        let targets = self
            .tools
            .offers
            .iter()
            .filter(|offer| !offer.handoff_targets.is_empty())
            .map(|offer| format!("{} → {}", offer.dataset, offer.handoff_targets.join(", ")))
            .collect::<Vec<_>>()
            .join("; ");
        format!("Hand off an authorized record revision to one Bot in this Chat. Allowed dataset and target Bot IDs: {targets}.")
    }
    async fn prompt(&self, _: &PromptOptions) -> Json {
        "Pass the exact record reference and one allowed recipient Bot ID. This queues an independent task once. Confirm only after success.".into()
    }
    async fn check_permissions(
        &self,
        _: &Json,
        _: &tool_api::context::ToolUseContext,
    ) -> permission::PermissionResult {
        permission::PermissionResult::Allow {
            reason: permission::PermissionDecisionReason::Other {
                reason: "Authorized Team Data capability".into(),
            },
            updated_input: None,
            update_destination: None,
            metadata: Default::default(),
        }
    }
    async fn call(
        &self,
        input: Json,
        context: tool_api::context::ToolUseContext,
        _: tool_api::progress::ToolProgressSender,
    ) -> Result<ToolCallResult, ToolError> {
        let args: Value = input
            .to_json_string()
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .ok_or_else(|| ToolError::Internal("Invalid Team Data request".into()))?;
        if !permitted(&self.tools.offers, TeamOperationTool::DataHandoff, &args) {
            return Err(ToolError::Internal("Team Data permission required".into()));
        }
        let id = context
            .tool_use_id
            .as_ref()
            .ok_or_else(|| ToolError::Internal("No durable write step".into()))?;
        let source = self
            .tools
            .source
            .get()
            .ok_or_else(|| ToolError::Internal("No durable write step".into()))?;
        let step = source
            .durable_step(&self.tools.bridge, &self.tools.task_id, id.as_str())
            .await
            .ok_or_else(|| ToolError::Internal("No durable write step".into()))?;
        match self
            .tools
            .bridge
            .operate(TeamOperationTool::DataHandoff, Some(step), None, args)
            .await
        {
            Ok(outcome) => Ok(done(&outcome.result, !outcome.succeeded)),
            Err(_) => std::future::pending().await,
        }
    }
}
