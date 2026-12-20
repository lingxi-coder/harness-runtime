//! Stdio simulation. No platform driver, account, credentials or model client.
//! Connect the Electron scenario to the same gate compiled into the orchestrator.
#[path = "../../../crates/orchestrator/src/desktop_assistance/gate.rs"]
mod gate;
use gate::DesktopAssistance;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio_util::sync::CancellationToken;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let gate = DesktopAssistance::default();
    let mut live = None;
    while let Some(line) = lines.next_line().await.unwrap() {
        let r: Value = serde_json::from_str(&line).unwrap();
        let id = r["turn_id"].as_u64().unwrap();
        let reply = match r["action"].as_str().unwrap() {
            "start" => {
                assert!(!gate.is_active());
                live = gate.begin(
                    id,
                    r["observe_only"].as_bool().unwrap(),
                    CancellationToken::new(),
                );
                let mut updates = live.as_ref().unwrap().subscribe();
                tokio::spawn(async move {
                    while let Some(update) = updates.next().await {
                        println!("{}", json!({"desktop_status": update}));
                    }
                });
                json!({"accepted":id,"events":true})
            }
            "renew" => {
                if gate.renew(id) {
                    json!({"renewed": id})
                } else {
                    Value::Null
                }
            }
            "stop" => json!({"turn_id":id,"inactive":!gate.request_stop(id)}),
            "decide" => {
                let rid = r["id"].as_u64().unwrap();
                if gate.decide(id, rid, r["allow"].as_bool().unwrap()) {
                    json!({"decided":rid})
                } else {
                    Value::Null
                }
            }
            "simulate" => {
                let turn = gate.current().unwrap();
                let name = r["name"].as_str().unwrap().to_string();
                let input = r["args"].to_string();
                tokio::spawn(async move {
                    let allowed = turn.permits(&name, &input)
                        && turn.authorize(&name, input, None).await
                        && turn.live();
                    if !allowed {
                        turn.block();
                    }
                    println!("{}", json!({"effect":name,"turn_id":id,"allowed":allowed}));
                });
                json!({"queued":true})
            }
            "end" => {
                drop(live.take());
                json!({"ended":id})
            }
            _ => panic!("unexpected simulation command"),
        };
        println!("{}", json!({"result":reply}));
    }
}
