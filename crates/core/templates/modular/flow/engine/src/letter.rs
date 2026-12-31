//! The mails that the engine sends.

use crate::mail::Mail;

/// A mail with a link. `App::letters` changes the text.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Letter {
    /// The link sets a new password. Valid for one hour.
    Reset,
    /// The link confirms the address. Valid for one day.
    Confirm,
    /// The link joins the organization `org`. Valid for one week. `by` is the email of the inviter.
    Invite { org: String, by: String },
}

pub(crate) fn worded(app: &str, to: &str, letter: &Letter, link: &str) -> Mail {
    match letter {
        Letter::Reset => Mail::new(
            to,
            &format!("Set a new password for {app}"),
            format!(
                "A new password was requested for this address. To set one, open this link within an hour:\n\n{link}\n\n\
                 If you did not request this, ignore this mail. Your password has not changed.\n"
            ),
        ),
        Letter::Confirm => Mail::new(
            to,
            &format!("Confirm your address for {app}"),
            format!(
                "To confirm this address, open this link within a day:\n\n{link}\n\n\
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
