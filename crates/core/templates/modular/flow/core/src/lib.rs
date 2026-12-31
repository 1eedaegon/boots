use flow::{App, Cx, Reply, Result, Sso, refuse};
use serde::{Deserialize, Serialize};

pub fn app() -> App {
    App::new(include_str!("../app.yaml"))
        .sso(Sso::google())
        .app_link("{{app_identifier}}")
        .on("summarize.ask", summarize_ask)
        .on("summarize.save", summarize_save)
}

#[derive(Serialize, Deserialize)]
struct Note {
    title: String,
    body: Option<String>,
    summary: Option<String>,
}

/// Placeholder for a call to a language model: returns a response word by word.
async fn summarize_ask(cx: Cx) -> Result {
    let note: Option<Note> = cx.get("note", cx.id()).await?;
    let body = note.and_then(|note| note.body).unwrap_or_default();
    if body.trim().is_empty() {
        return Err(refuse("there is nothing to summarize"));
    }
    let words: Vec<&str> = body.split_whitespace().take(12).collect();
    for word in &words {
        cx.emit(word);
    }
    Ok(Reply::out(words.join(" ")))
}

async fn summarize_save(cx: Cx) -> Result {
    let note: Option<Note> = cx.get("note", cx.id()).await?;
    let note = note.ok_or_else(|| refuse("the note is gone"))?;
    let summary = Some(cx.from::<String>("ask")?);
    cx.put("note", cx.id(), Note { summary, ..note }).await?;
    Ok(Reply::done())
}
