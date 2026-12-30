//! An app of organizations whose handlers try to reach what is not theirs.

use flow::{App, Client, Cx, Reply, Result, Tester, Value, json, refuse};

pub const YAML: &str = include_str!("../desk.yaml");

pub fn desk() -> App {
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
        .on("think.long", |cx: Cx| async move {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            cx.put("project", cx.id(), json!({"name": "late"})).await?;
            Ok(Reply::done())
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
    match std::env::var("TEST_DATABASE_URL") {
        Ok(url) => Tester::over(desk(), &url).await,
        Err(_) => Tester::new(desk()),
    }
}

/// The id of a new project named `x`, made by `who`.
pub async fn project(who: &Client) -> String {
    let made = who.post("/project", json!({"name": "x"})).await;
    assert_eq!(made.status, 201, "{made:?}");
    made.body["id"].as_str().unwrap().to_owned()
}
