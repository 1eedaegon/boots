use flow::{Tester, json};
use {{project_name_snake}}_core::app;

#[tokio::test]
async fn a_note_is_summarized_for_its_owner_only() {
    let tester = Tester::new(app());
    let (owner, other) = (tester.customer().await, tester.customer().await);
    let note = owner.post("/note", json!({"title": "Tea", "body": "Boil the water first."})).await;
    assert_eq!(note.status, 201, "{note:?}");
    let path = format!("/note/{}", note.body["id"].as_str().unwrap());

    assert_eq!(other.post(&format!("{path}/summarize"), ()).await.status, 404);
    let run = owner.post(&format!("{path}/summarize"), ()).await;

    assert_eq!(run.state(), "done", "{run:?}");
    assert_eq!(owner.get(&path).await.body["summary"], "Boil the water first.");
}

#[tokio::test]
async fn an_empty_note_is_not_summarized() {
    let tester = Tester::new(app());
    let owner = tester.customer().await;
    let note = owner.post("/note", json!({"title": "Empty"})).await;

    let run = owner.post(&format!("/note/{}/summarize", note.body["id"].as_str().unwrap()), ()).await;

    assert_eq!((run.state(), run.error()), ("failed", "there is nothing to summarize"));
}
