//! What the app writes to people of its own accord, and in what words.

use crate::mail::Mail;

/// A mail the app sends with a link in it. `App::letters` gives them other words.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Letter {
    /// The link sets a new password, within an hour.
    Reset,
    /// The link shows that the address is theirs, within a day.
    Confirm,
    /// The link joins the organization `org`, within a week. `by` is the email of who asks them to.
    Invite { org: String, by: String },
}

pub(crate) fn worded(app: &str, to: &str, letter: &Letter, link: &str) -> Mail {
    match letter {
        Letter::Reset => Mail::new(
            to,
            &format!("Set a new password for {app}"),
            format!(
                "Someone asked for a new password for this address. To set one, open this link within an hour:\n\n{link}\n\n\
                 If it was not you, ignore this mail. Your password stays as it is.\n"
            ),
        ),
        Letter::Confirm => Mail::new(
            to,
            &format!("Confirm your address for {app}"),
            format!(
                "To confirm that this address is yours, open this link within a day:\n\n{link}\n\n\
                 If you did not sign up for {app}, ignore this mail.\n"
            ),
        ),
        Letter::Invite { org, by } => Mail::new(
            to,
            &format!("{by} invites you to {app}"),
            format!("{by} invites you to join \"{org}\" in {app}. To join, open this link within a week:\n\n{link}\n"),
        ),
    }
}
