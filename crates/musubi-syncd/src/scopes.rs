//! The OAuth permissions a sign-in asks for: the operator's list from the
//! configuration, checked against what the core can work with. Each provider
//! with OAuth accounts has one [`Scopes`] table.

/// The permissions of one provider.
pub(crate) struct Scopes {
    /// The setting holding the operator's list, for error messages.
    setting: &'static str,
    /// Always asked first: the sign-in itself needs them. Not in the setting.
    always: &'static [&'static str],
    /// Asked when the setting is missing.
    default: &'static [&'static str],
    /// Everything the setting may name.
    known: &'static [&'static str],
    /// A list naming one of the first must name one of the second: alone,
    /// the first give a kind the core can only partly use.
    needs: &'static [(&'static [&'static str], &'static [&'static str])],
}

const CALENDAR_READONLY: &str = "https://www.googleapis.com/auth/calendar.readonly";
const CALENDAR_LIST: &str = "https://www.googleapis.com/auth/calendar.calendarlist";
const CALENDAR_LIST_READONLY: &str =
    "https://www.googleapis.com/auth/calendar.calendarlist.readonly";
const CALENDAR_CALENDARS: &str = "https://www.googleapis.com/auth/calendar.calendars";
const CALENDAR_EVENTS: &str = "https://www.googleapis.com/auth/calendar.events";
const TASKS: &str = "https://www.googleapis.com/auth/tasks";
const CONTACTS: &str = "https://www.googleapis.com/auth/contacts";

/// Google's (the "Authorization scopes" of each method's reference page):
///
/// - `calendarList.list` takes `calendar.readonly`, `calendar.calendarlist` or
///   `calendar.calendarlist.readonly`;
/// - `events.*` and `channels.stop` take `calendar.events`;
/// - Tasks takes `tasks`, People `contacts`, reads and writes alike.
///
/// The core calls nothing that needs `calendar.calendars`; it is known because
/// an application sharing the OAuth client may ask for it.
///
/// The user may untick any of them on the consent screen, and a kind may be
/// left out here: discovery then reports the kind as unauthorized instead of
/// failing.
pub(crate) const GOOGLE: Scopes = Scopes {
    setting: "google.scopes",
    // The callback names the account by the `id_token`.
    always: &["openid"],
    default: &[CALENDAR_READONLY, CALENDAR_EVENTS, TASKS, CONTACTS],
    known: &[
        CALENDAR_READONLY,
        CALENDAR_LIST,
        CALENDAR_LIST_READONLY,
        CALENDAR_CALENDARS,
        CALENDAR_EVENTS,
        TASKS,
        CONTACTS,
    ],
    needs: &[
        (
            &[
                CALENDAR_READONLY,
                CALENDAR_LIST,
                CALENDAR_LIST_READONLY,
                CALENDAR_CALENDARS,
            ],
            &[CALENDAR_EVENTS],
        ),
        (
            &[CALENDAR_EVENTS],
            &[CALENDAR_READONLY, CALENDAR_LIST, CALENDAR_LIST_READONLY],
        ),
    ],
};

impl Scopes {
    /// The space-separated `scope` parameter (RFC 6749 3.3) for the operator's
    /// list `set`, in its order; the default without one. An error names an
    /// unknown entry by its place, never its text: it may be a secret pasted
    /// into the wrong setting, and the error reaches the log.
    pub(crate) fn request(&self, set: Option<&[String]>) -> Result<String, String> {
        let setting = self.setting;
        let asked: Vec<&str> = match set {
            None => self.default.to_vec(),
            Some(list) => list.iter().map(String::as_str).collect(),
        };
        if asked.is_empty() {
            return Err(format!(
                "{setting} is empty; leave it out for the default permissions"
            ));
        }
        if let Some(at) = asked.iter().position(|s| !self.known.contains(s)) {
            return Err(format!(
                "{setting}: entry {} is not a known permission; known are {}",
                at + 1,
                self.known.join(", ")
            ));
        }
        for (these, need) in self.needs {
            if let Some(s) = asked.iter().find(|s| these.contains(s))
                && !asked.iter().any(|s| need.contains(s))
            {
                return Err(format!(
                    "{setting}: {s} needs one of {} too",
                    need.join(", ")
                ));
            }
        }
        Ok([self.always, &asked].concat().join(" "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn google(list: &[&str]) -> Result<String, String> {
        let list: Vec<String> = list.iter().map(|s| (*s).to_owned()).collect();
        GOOGLE.request(Some(&list))
    }

    /// Spelled out: the request of every node without the setting.
    #[test]
    fn without_the_setting_the_request_is_the_one_before_it_existed() {
        assert_eq!(
            GOOGLE.request(None).as_deref(),
            Ok("openid https://www.googleapis.com/auth/calendar.readonly \
                https://www.googleapis.com/auth/calendar.events \
                https://www.googleapis.com/auth/tasks \
                https://www.googleapis.com/auth/contacts")
        );
    }

    #[test]
    fn only_lists_the_core_can_work_with_are_accepted() {
        assert_eq!(
            google(&[CALENDAR_EVENTS, CALENDAR_LIST, CALENDAR_CALENDARS, TASKS]),
            Ok(format!(
                "openid {CALENDAR_EVENTS} {CALENDAR_LIST} {CALENDAR_CALENDARS} {TASKS}"
            ))
        );
        assert_eq!(google(&[TASKS]), Ok(format!("openid {TASKS}")));
        for (bad, why) in [
            (&[][..], "empty"),
            (&["calendar.events"], "entry 1 is not"),
            (&[TASKS, "https://mail.google.com/"], "entry 2 is not"),
            (&[CALENDAR_LIST, TASKS], "needs one of"),
            (&[CALENDAR_READONLY], "needs one of"),
            (&[CALENDAR_EVENTS, CALENDAR_CALENDARS], "needs one of"),
        ] {
            let e = google(bad).expect_err(why);
            assert!(e.contains("google.scopes") && e.contains(why), "{e}");
            assert!(!e.contains("mail.google.com"), "{e}");
        }
    }
}
