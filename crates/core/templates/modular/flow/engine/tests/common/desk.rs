//! An app of organizations whose handlers try to reach what is not theirs.

use std::sync::Arc;

use flow::{App, Client, Cx, Reply, Result, Tester, Value, json, refuse};
use tokio::sync::Notify;

pub const YAML: &str = include_str!("../desk.yaml");

/// Holds the step `think.long` until a test did something meanwhile.
#[derive(Default)]
pub struct Held {
    began: Notify,
    goes: Notify,
}

#[allow(dead_code, reason = "only some tests hold it")]
impl Held {
    /// Does `work` while the step is under way, and then lets it go on.
    pub async fn meanwhile<T>(&self, work: impl Future<Output = T>) -> T {
        self.began.notified().await;
        let done = work.await;
        self.goes.notify_one();
        done
    }
}

#[allow(dead_code, reason = "not all tests start from it")]
pub fn desk() -> App {
    desk_held(None)
}

fn desk_held(held: Option<Arc<Held>>) -> App {
    App::new(YAML)
        .on("archive.mark", |cx: Cx| async move {
            let mut project: Value = cx.mine("project", cx.id()).await?;
            project["state"] = json!("archived");
            cx.put("project", cx.id(), project).await?;
            let seen: Vec<Value> = cx.list("project", None, 100).await?;
            Ok(Reply::out(json!({"org": cx.org(), "grade": cx.grade(), "seen": seen.len()})))
        })
        .on("look.see", |_| async { Ok(Reply::done()) })
        .on("delete.gone", |_| async { Ok(Reply::done()) })
        .on("reach.try", reach)
        .on("record.write", |cx: Cx| async move {
            cx.put("log", &format!("made-{}", cx.id()), json!({"project": cx.id(), "note": cx.org()})).await?;
            Ok(Reply::done())
        })
        .on("remind.write", |cx: Cx| async move {
            cx.put("log", &format!("due-{}", cx.id()), json!({"project": cx.id(), "note": "due"})).await?;
            Ok(Reply::done())
        })
        .on("greet.write", |cx: Cx| async move {
            cx.put("log", &format!("met-{}", cx.by()), json!({"note": "hello"})).await?;
            Ok(Reply::done())
        })
        .on("think.long", move |cx: Cx| {
            let held = held.clone();
            async move {
                if let Some(held) = held {
                    held.began.notify_one();
                    held.goes.notified().await;
                }
                cx.put("project", cx.id(), json!({"name": "late"})).await?;
                Ok(Reply::done())
            }
        })
        .on("slow.wait", |cx: Cx| async move {
            for n in 0..600 {
                cx.emit(n);
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            Ok(Reply::done())
        })
        .on("stray.write", |cx: Cx| async move {
            cx.put("project", cx.id(), json!({"name": "nobody's"})).await?;
            Ok(Reply::done())
        })
}

/// Tries to get at the project that the input names, by each way there is.
async fn reach(cx: Cx) -> Result {
    let input: Value = cx.input()?;
    let id = input["project"].as_str().unwrap_or_default();
    let found = match input["how"].as_str().unwrap_or_default() {
        "get" => cx.get::<Value>("project", id).await?.is_some(),
        "mine" => cx.mine::<Value>("project", id).await.is_ok(),
        "put" => cx.put("project", id, json!({"name": "taken"})).await.is_ok(),
        "delete" => cx.delete("project", id).await.is_ok(),
        "tell" => cx.tell("project.created", id, json!({})).await.is_ok(),
        "org" => cx.tell("org.joined", id, json!({})).await.is_ok(),
        "find" => cx.find::<Value>("project", json!({"name": "x"}), 100).await?.iter().any(|one| one["id"] == id),
        "list" => cx.list::<Value>("project", None, 100).await?.iter().any(|one| one["id"] == id),
        "owned" => cx.list::<Value>("project", Some("another"), 100).await.is_ok(),
        _ => return Err(refuse("how?")),
    };
    Ok(Reply::out(json!({"found": found})))
}

#[allow(dead_code, reason = "the tests inside the engine make their own")]
pub async fn tester() -> Tester {
    over(desk()).await
}

#[allow(dead_code, reason = "only some tests hold a step")]
pub async fn tester_held() -> (Tester, Arc<Held>) {
    let held = Arc::new(Held::default());
    (over(desk_held(Some(Arc::clone(&held)))).await, held)
}

#[allow(dead_code, reason = "the tests inside the engine make their own")]
async fn over(app: App) -> Tester {
    match std::env::var("TEST_DATABASE_URL") {
        Ok(url) => Tester::over(app, &url).await,
        Err(_) => Tester::new(app),
    }
}

/// The id of a new project named `x`, made by `who`.
pub async fn project(who: &Client) -> String {
    let made = who.post("/project", json!({"name": "x"})).await;
    assert_eq!(made.status, 201, "{made:?}");
    made.body["id"].as_str().unwrap().to_owned()
}
