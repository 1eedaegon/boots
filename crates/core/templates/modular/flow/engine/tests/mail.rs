//! Mail that flows send.

use flow::{App, Cx, Mail, Reply, Tester, Value, json};

const YAML: &str = r"
name: letters
records: {}
flows:
  greet:
    on: POST /greet
    as: customer
    input: { to: text! }
    steps:
      send: { call: true }
      done: { after: send }
  hasty:
    on: POST /hasty
    as: customer
    steps:
      send:
";

fn app() -> App {
    let greeting = |to: &str| Mail::new(to, "Hello", "Welcome").html("<p>Welcome</p>");
    App::new(YAML)
        .on("greet.send", move |cx: Cx| async move {
            let input: Value = cx.input()?;
            cx.send(greeting(input["to"].as_str().unwrap_or_default())).await?;
            Ok(Reply::out(json!({"key": cx.key()})))
        })
        .on("greet.done", |_| async { Ok(Reply::done()) })
        .on("hasty.send", move |cx: Cx| async move {
            cx.send(greeting("ann@example.com")).await?;
            Ok(Reply::done())
        })
}

#[tokio::test]
async fn a_call_step_sends_mail() {
    let tester = Tester::new(app());
    let ann = tester.customer().await;
    let run = ann.post("/greet", json!({"to": "bob@example.com"})).await;
    assert_eq!(ann.get(&format!("/runs/{}", run.body["id"].as_str().unwrap())).await.state(), "done");
    let mails = tester.mails("bob@example.com");
    assert_eq!(mails.len(), 1);
    assert_eq!((mails[0].subject.as_str(), mails[0].html.as_deref()), ("Hello", Some("<p>Welcome</p>")));
    assert!(mails[0].key.ends_with("/send"), "{}", mails[0].key);
}

#[tokio::test]
async fn a_step_that_writes_sends_none() {
    let tester = Tester::new(app());
    let run = tester.customer().await.post("/hasty", json!({})).await;
    assert_eq!(run.state(), "failed");
    assert!(tester.mails("ann@example.com").is_empty());
}

#[test]
fn a_function_is_a_mailer() {
    let _ = app()
        .mailer(|mail: Mail| async move { if mail.to.is_empty() { Err(flow::refuse("to whom?")) } else { Ok(()) } });
}
