//! Sends mail over SMTP, as `SMTP_URL` and `MAIL_FROM` say.

use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use lettre::message::{Mailbox, MultiPart};
use lettre::transport::smtp;
use lettre::{Address, AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use sha2::{Digest, Sha256};

use crate::cx::{Error, Result, broken, refuse};
use crate::mail::{Mail, Mailer};

const LONGEST_WAIT: Duration = Duration::from_secs(20);

struct Smtp {
    transport: AsyncSmtpTransport<Tokio1Executor>,
    from: Mailbox,
}

/// What `SMTP_URL` says to print mail, as `boots dev` does. Mail may hold links that
/// sign someone in, so nothing else prints it.
const PRINT: &str = "print";

/// What sends mail if the app names nothing: the server of `SMTP_URL`, if it is set.
pub(super) fn from_env() -> std::result::Result<Option<Arc<dyn Mailer>>, String> {
    let Some(url) = super::var("SMTP_URL") else {
        return Ok(None);
    };
    if url == PRINT {
        return Ok(Some(Arc::new(printed)));
    }
    let from = super::var("MAIL_FROM").ok_or("MAIL_FROM is not set: the address that mail is from")?;
    Ok(Some(Arc::new(Smtp::new(&url, &from)?)))
}

async fn printed(mail: Mail) -> Result<()> {
    eprintln!("This mail is printed and not sent\nto: {}\n{}\n\n{}", mail.to, mail.subject, mail.text);
    Ok(())
}

impl Smtp {
    fn new(url: &str, from: &str) -> std::result::Result<Self, String> {
        // The URL holds a password, so it is in no message.
        let transport = AsyncSmtpTransport::<Tokio1Executor>::from_url(&encrypted(url)?)
            .map_err(|_| "SMTP_URL is not an address such as smtps://user:password@host:465")?;
        let from = from
            .parse()
            .map_err(|_| format!("MAIL_FROM: `{from}` is not an address such as App <no-reply@example.com>"))?;
        Ok(Self { transport: transport.timeout(Some(LONGEST_WAIT)).build(), from })
    }

    fn message(&self, mail: &Mail) -> Result<Message> {
        // The address alone: with a name before it, it would not be the one that was checked.
        let to: Address = mail.to.parse().map_err(|_| refuse("this is not an email address"))?;
        // A mail sent twice is known by its id to be the same.
        let id: String = Sha256::digest(&mail.key).iter().take(16).map(|byte| format!("{byte:02x}")).collect();
        let builder = Message::builder()
            .from(self.from.clone())
            .to(to.into())
            .subject(&mail.subject)
            .message_id(Some(format!("<{id}@{}>", self.from.email.domain())));
        let message = match &mail.html {
            Some(html) => builder.multipart(MultiPart::alternative_plain_html(mail.text.clone(), html.clone())),
            None => builder.body(mail.text.clone()),
        };
        Ok(message?)
    }
}

impl Mailer for Smtp {
    fn send(&self, mail: Mail) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let message = self.message(&mail)?;
            self.transport.send(message).await.map(|_| ()).map_err(|error| why(&error))
        })
    }
}

/// An address that the server turns down for good is not tried again.
fn why(error: &smtp::Error) -> Error {
    let of_address = error.status().is_some_and(|code| code.to_string().starts_with("55"));
    if of_address { refuse("the mail server does not take this address") } else { broken(format!("mail: {error}")) }
}

/// `url`, with TLS asked for unless it says otherwise or names this machine.
fn encrypted(url: &str) -> std::result::Result<String, String> {
    let bad = || "SMTP_URL is not an address such as smtps://user:password@host:465".to_owned();
    let (scheme, rest) = url.split_once("://").ok_or_else(bad)?;
    let host = rest.split(['/', '?']).next().unwrap_or_default();
    let host = host.rsplit('@').next().unwrap_or_default();
    let local = ["localhost", "127.0.0.1", "[::1]"]
        .iter()
        .any(|own| host.strip_prefix(own).is_some_and(|port| port.is_empty() || port.starts_with(':')));
    let query = rest.rsplit('@').next().unwrap_or_default().split_once('?').map(|(_, query)| query);
    let says = query.is_some_and(|query| query.split('&').any(|one| one.starts_with("tls=")));
    if !scheme.eq_ignore_ascii_case("smtp") || local || says {
        return Ok(url.to_owned());
    }
    Ok(format!("{url}{}tls=required", if query.is_some() { '&' } else { '?' }))
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    use super::*;

    /// Takes one mail as a server does, answering `to_rcpt` to its address, and returns what it was sent.
    async fn takes_one(listener: TcpListener, to_rcpt: &'static str) -> String {
        let (stream, _) = listener.accept().await.unwrap();
        let (reader, mut writer) = stream.into_split();
        let mut lines = BufReader::new(reader).lines();
        let (mut said, mut in_data) = (String::new(), false);
        writer.write_all(b"220 test\r\n").await.unwrap();
        while let Ok(Some(line)) = lines.next_line().await {
            said.push_str(&line);
            said.push('\n');
            let command = line.split([' ', ':']).next().unwrap_or_default().to_owned();
            let answer = match command.as_str() {
                "." => "250 taken",
                _ if in_data => continue,
                "RCPT" => to_rcpt,
                "DATA" => "354 go on",
                "QUIT" => break,
                _ => "250 ok",
            };
            in_data = command == "DATA" && answer.starts_with("354");
            writer.write_all(format!("{answer}\r\n").as_bytes()).await.unwrap();
        }
        said
    }

    async fn sent(mail: Mail, to_rcpt: &'static str) -> (Result<()>, String) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("smtp://{}", listener.local_addr().unwrap());
        let taking = tokio::spawn(takes_one(listener, to_rcpt));
        let smtp = Smtp::new(&url, "Desk <no-reply@example.com>").unwrap();
        let done = smtp.send(mail).await;
        drop(smtp);
        (done, taking.await.unwrap())
    }

    fn mail(to: &str) -> Mail {
        Mail { key: "run/step".to_owned(), ..Mail::new(to, "Hello", "Plain words") }
    }

    #[tokio::test]
    async fn a_mail_reaches_the_server_with_the_same_id_each_time() {
        let (done, said) = sent(mail("ann@example.com").html("<p>Marked up</p>"), "250 ok").await;
        done.unwrap();
        for part in
            ["RCPT TO:<ann@example.com>", "Subject: Hello", "Plain words", "<p>Marked up</p>", "no-reply@example.com"]
        {
            assert!(said.contains(part), "{part} is not in {said}");
        }
        let id = |said: &str| said.lines().find(|line| line.starts_with("Message-ID:")).unwrap().to_owned();
        let (_, again) = sent(mail("ann@example.com"), "250 ok").await;
        assert_eq!(id(&said), id(&again));
    }

    #[tokio::test]
    async fn only_what_may_pass_is_tried_again() {
        assert!(sent(mail("gone@example.com"), "550 no such user").await.0.unwrap_err().refused);
        assert!(!sent(mail("ann@example.com"), "451 try later").await.0.unwrap_err().refused);
        let smtp = Smtp::new("smtp://127.0.0.1:1", "a@example.com").unwrap();
        for odd in [
            "nobody",
            "x<ann@example.com>",
            "Ann <ann@example.com>",
            "ann@example.com\r\nBcc: eve@example.com",
            "ann@example.com, eve@example.com",
        ] {
            assert!(smtp.message(&mail(odd)).unwrap_err().refused, "{odd}");
        }
        assert!(!smtp.send(mail("ann@example.com")).await.unwrap_err().refused);
    }

    #[tokio::test]
    async fn a_subject_adds_no_header() {
        let smtp = Smtp::new("smtp://127.0.0.1:1", "a@example.com").unwrap();
        let odd = Mail { subject: "Hi\r\nBcc: eve@example.com".to_owned(), ..mail("ann@example.com") };
        let written = smtp.message(&odd).map(|message| String::from_utf8(message.formatted()).unwrap());
        assert!(written.is_err() || !written.unwrap().contains("\nBcc:"));
    }

    #[test]
    fn a_password_is_not_sent_in_the_clear() {
        assert_eq!(encrypted("smtp://u:p@mail.test:587").unwrap(), "smtp://u:p@mail.test:587?tls=required");
        assert_eq!(encrypted("smtp://localhost.evil.test").unwrap(), "smtp://localhost.evil.test?tls=required");
        assert_eq!(encrypted("SMTP://mail.test").unwrap(), "SMTP://mail.test?tls=required");
        for password in ["atls=1", "a?tls=none", "a&tls=none"] {
            let url = format!("smtp://u:{password}@mail.test");
            assert!(encrypted(&url).unwrap().ends_with("@mail.test?tls=required"), "{password}");
        }
        for kept in ["smtps://u:p@mail.test", "smtp://localhost:1025", "smtp://mail.test?tls=opportunistic"] {
            assert_eq!(encrypted(kept).unwrap(), kept);
        }
        assert!(encrypted("mail.test").is_err());
        assert!(!Smtp::new("smtp://u:secret@", "a@example.com").err().unwrap_or_default().contains("secret"));
    }
}
