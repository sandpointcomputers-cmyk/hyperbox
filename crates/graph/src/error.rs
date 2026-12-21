//! Graph HTTP failures to this crate's [`Error`], sorted by what the app does about them.
//!
//! | Graph says | Error |
//! | --- | --- |
//! | 401, also after one token refresh | `Auth`: sign in again |
//! | 403 with `AADSTS65001` or `consent_required` | `Blocked(AdminConsent)` |
//! | 403 `ErrorAccessDenied` or `Authorization_RequestDenied` to the calendar list, a delta page or a send | `Blocked(AdminConsent)`: the tenant did not approve Hyperbox (for a send: the token has no `Mail.Send`) |
//! | other 403 (one event read, such as a private master in a shared calendar; a write to a calendar the person cannot change) | `Rejected` |
//! | a delta answer 410, or a 4xx with `syncStateNotFound` or `resyncRequired` | `CursorExpired`: sync again from the start (the calendar window, the mail folder) |
//! | a `calendarView/delta` 5xx with `ErrorExceededFindCountLimit` that cannot split further (at the smallest slice or slice cap) | `Rejected`: retrying the same slice gives the same refusal |
//! | a `calendarView/delta` 5xx with `ErrorExceededFindCountLimit` on a `$skiptoken` or delta page | `CursorExpired`: drop staged progress and sync again from the start |
//! | other 404, 410 | `NotFound` |
//! | a message's MIME: 404 without `ErrorItemNotFound` | `Server`: the message may still be there |
//! | a message's MIME over 64 MB | `Rejected`: the same message is always as large |
//! | 412, or 409 `ErrorIrresolvableConflict`, to a write | the write's `Conflict` with the server copy (`write.rs`), never an error |
//! | 413 to a send | `Rejected`: the message is too large to send through Graph |
//! | (no request) a message over the `sendMail` limit | `Invalid`: too large to send through Microsoft, not sent |
//! | 429 | `Server` with `retry_after` (30 s when Graph names no time) |
//! | 5xx | `Server` with `retry_after` from the `Retry-After` header |
//! | to a send: a 5xx (a 503 too) without `Retry-After`, an answer cut before or after a non-2xx status line (also a 503 with `Retry-After`, a 429, a 401) | `SendUnconfirmed`: Graph may have taken the message; only the person sends it again |
//! | to a send: a whole 503 with `Retry-After`, a whole 429 | `Server` with `retry_after`: Graph was busy and did not take it |
//! | to a send: an answer cut after a 2xx status line | a success (`send.rs`): Graph took the message |
//! | other 4xx, a 3xx (never followed off the origin) | `Rejected`: retrying does not help |
//! | no connection, an answer that was cut | `Offline` |
//! | a body that is not Graph's JSON, longer than the limit, a link off Graph | `Server`: a later try can work |
//!
//! The busy answers are the [`busy`] hook of the account's `Http`: it holds every request of the
//! mailbox for that long before the error is made. No text holds a URL, an id, a token or
//! Graph's own message (it can name the mailbox); only the status and Graph's error code.

use hyperbox_core::contract;
use hyperbox_net::Transport;
use hyperbox_net::http::retry_after;
use reqwest::StatusCode;
use reqwest::header::HeaderMap;
use serde::Deserialize;

pub use contract::{Blocked, Error, Result};

/// Seconds to wait after a 429 without `Retry-After`.
const BUSY_WAIT: u64 = 30;

/// The `ResponseHook`: the seconds to wait after a "too much, slow down" answer. A 429 is
/// also Graph's answer to a fifth request in flight (`MailboxConcurrency`).
pub(crate) fn busy(status: StatusCode, headers: &HeaderMap, body: &[u8]) -> Option<u64> {
    match status {
        StatusCode::TOO_MANY_REQUESTS => retry_after(headers).or(Some(BUSY_WAIT)),
        s if s.is_server_error() && !is_find_count_limit(s, body) => retry_after(headers),
        _ => None,
    }
}

/// What a failure means depends on the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Asked {
    /// The calendar list: a 403 means the tenant did not approve the app.
    Read,
    /// A delta page: as `Read`, and also `CursorExpired`.
    Delta,
    /// One event (a series master): a 403 is about that event only.
    Item,
    /// A write to one event: a 403 is about that event or calendar.
    Write,
    /// A message to send: a 403 means the token has no `Mail.Send`, and a lost answer is
    /// `SendUnconfirmed`.
    Send,
}

/// The server's copy changed since the etag a write sent: 412, or 409 with
/// `ErrorIrresolvableConflict` (some Outlook paths answer so).
pub(crate) fn is_conflict(status: StatusCode, body: &[u8]) -> bool {
    status == StatusCode::PRECONDITION_FAILED
        || (status == StatusCode::CONFLICT
            && code(body).is_some_and(|c| c.eq_ignore_ascii_case("ErrorIrresolvableConflict")))
}

/// Graph has no such item: a 404 with `ErrorItemNotFound`. Another 404 says nothing of it.
pub(crate) fn is_item_not_found(status: StatusCode, body: &[u8]) -> bool {
    status == StatusCode::NOT_FOUND
        && code(body).is_some_and(|c| c.eq_ignore_ascii_case("ErrorItemNotFound"))
}

/// Graph refused a create because an event with its `transactionId` exists: the create was
/// made by an earlier try.
pub(crate) fn is_duplicate_transaction(status: StatusCode, body: &[u8]) -> bool {
    status.is_client_error()
        && code(body).is_some_and(|c| c.eq_ignore_ascii_case("ErrorDuplicateTransactionId"))
}

/// Exchange Online refused a `calendarView` query because expanding its recurring events passed
/// the server's item limit (1,000 items): a narrower time window fits under it.
pub(crate) fn is_find_count_limit(status: StatusCode, body: &[u8]) -> bool {
    status.is_server_error()
        && code(body).is_some_and(|c| c.eq_ignore_ascii_case("ErrorExceededFindCountLimit"))
}

/// The error for an answer that is not a success.
pub(crate) fn from_status(
    status: StatusCode,
    busy: Option<u64>,
    body: &[u8],
    asked: Asked,
) -> Error {
    let code = code(body);
    let message = match &code {
        Some(code) => format!("Microsoft Graph answered {status} ({code})"),
        None => format!("Microsoft Graph answered {status}"),
    };
    let is = |names: &[&str]| {
        code.as_deref()
            .is_some_and(|c| names.iter().any(|n| c.eq_ignore_ascii_case(n)))
    };
    if status == StatusCode::FORBIDDEN {
        let text = String::from_utf8_lossy(body);
        let consent = text.contains("AADSTS65001") || text.contains("consent_required");
        let denied = is(&["ErrorAccessDenied", "Authorization_RequestDenied"]);
        if consent || (denied && matches!(asked, Asked::Read | Asked::Delta | Asked::Send)) {
            return Error::Blocked {
                reason: Blocked::AdminConsent,
                help: None,
            };
        }
    }
    if asked == Asked::Delta
        && (status == StatusCode::GONE
            || (status.is_client_error() && is(&["syncStateNotFound", "resyncRequired"])))
    {
        return Error::CursorExpired("the delta link expired: sync again from the start".into());
    }
    if asked == Asked::Send {
        if status == StatusCode::PAYLOAD_TOO_LARGE {
            return send_too_large();
        }
        // A 5xx can come after Graph took the message. Only a 503 that names its wait is
        // Graph's "busy, not taken".
        let throttled = status == StatusCode::SERVICE_UNAVAILABLE && busy.is_some();
        if status.is_server_error() && !throttled {
            return Error::SendUnconfirmed;
        }
    }
    match status {
        StatusCode::UNAUTHORIZED => Error::Auth(message),
        StatusCode::NOT_FOUND | StatusCode::GONE => Error::NotFound(message),
        _ if busy.is_some() => Error::Server {
            message,
            retry_after: busy,
        },
        s if s.is_server_error() => Error::Server {
            message,
            retry_after: None,
        },
        _ => Error::Rejected(message),
    }
}

/// Graph's error code (`{"error":{"code":"…"}}`), only when it is a plain name: the code is
/// shown, the message never.
fn code(body: &[u8]) -> Option<String> {
    #[derive(Deserialize)]
    struct Body {
        error: Inner,
    }
    #[derive(Deserialize)]
    struct Inner {
        code: String,
    }
    let code = serde_json::from_slice::<Body>(body).ok()?.error.code;
    let plain = !code.is_empty()
        && code.len() <= 64
        && code
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.');
    plain.then_some(code)
}

/// A request without a whole answer. The transport's text holds no URL.
pub(crate) fn from_transport(err: Transport) -> Error {
    match err {
        Transport::Invalid(text) => Error::Invalid(format!("bad Microsoft Graph request: {text}")),
        Transport::Offline(text) | Transport::Cut { message: text, .. } => {
            Error::Offline(format!("Microsoft Graph is not reachable: {text}"))
        }
    }
}

/// A send without a whole answer and without a 2xx status line (`Api` reads that one as a
/// success). Only a request that never reached Graph, or a 4xx, may be sent again.
pub(crate) fn from_send_transport(err: Transport) -> Error {
    match err {
        Transport::Cut {
            status: Some(status),
            ..
        } if status.is_client_error() => from_status(status, None, &[], Asked::Send),
        Transport::Cut { .. } => Error::SendUnconfirmed,
        other => from_transport(other),
    }
}

/// Graph refused a message over its request limit for `sendMail` (413).
pub(crate) fn send_too_large() -> Error {
    Error::Rejected("message too large to send through Microsoft".into())
}

/// A message over Graph's request limit, found before any request: not a refusal by the
/// server, so its text for people says only that it is too large.
pub(crate) fn too_large_to_send() -> Error {
    Error::Invalid(
        "This message is too large to send through Microsoft (4 MB at most). It was not sent."
            .into(),
    )
}

/// A message whose text and inline parts are over Graph's request limit even without its
/// attachments: no draft can hold it.
pub(crate) fn body_too_large_to_send() -> Error {
    Error::Invalid(
        "The text of this message is too large to send through Microsoft (about 3 MB without \
         attachments). It was not sent."
            .into(),
    )
}

/// A draft whose text and inline parts are over Graph's request limit even without its
/// attachments: Microsoft's server cannot keep a copy of it. The draft stays on this device.
pub(crate) fn draft_too_large() -> Error {
    Error::Invalid(
        "The text of this draft is too large to keep a copy on Microsoft's server (about 3 MB \
         without attachments). The draft is still on this device."
            .into(),
    )
}

/// A large message needs its Message-ID: a retry finds the draft of an earlier try by it.
pub(crate) fn no_message_id() -> Error {
    Error::Invalid("This message has no Message-ID. It was not sent.".into())
}

/// The mailbox has a folder named like the hidden folder of outgoing drafts, and it is not
/// hidden: it is the person's, and drafts never go there.
pub(crate) fn outgoing_taken() -> Error {
    Error::Rejected("a folder in this mailbox has the name Hyperbox uses for large messages".into())
}

/// Graph said the hidden folder exists (409), and a look did not find it yet: a new try
/// looks again.
pub(crate) fn outgoing_folder_not_listed() -> Error {
    server("Microsoft Graph did not list the folder of large messages yet")
}

/// An upload session's `uploadUrl` on a host Microsoft does not document for it: the file's
/// bytes never go there, and each new try would get the same link.
pub(crate) fn foreign_upload_link() -> Error {
    Error::Rejected("Microsoft Graph sent an upload link to another address".into())
}

/// The outgoing folder or a draft in it was gone before `send`: a new try makes them again.
pub(crate) fn outgoing_draft_missing() -> Error {
    server("Microsoft Graph did not find the draft of a large message")
}

/// An upload session's answer that is not the next step. Its pre-authenticated link expired
/// (401, 403, 404) or Outlook was busy (429, 5xx): a new try makes a new draft and session.
/// Outlook refused the size (413) or the bytes (another 4xx): `Rejected`.
pub(crate) fn upload_failed(status: StatusCode, busy: Option<u64>) -> Error {
    let message = format!("Outlook answered {status} to an attachment upload");
    let again = busy.is_some()
        || status.is_success()
        || status.is_server_error()
        || matches!(
            status,
            StatusCode::UNAUTHORIZED
                | StatusCode::FORBIDDEN
                | StatusCode::NOT_FOUND
                | StatusCode::TOO_MANY_REQUESTS
        );
    if again {
        return Error::Server {
            message,
            retry_after: busy,
        };
    }
    Error::Rejected(message)
}

/// A success answer whose body is not the JSON Graph documents.
pub(crate) fn unreadable() -> Error {
    server("Microsoft Graph sent an answer this app cannot read")
}

/// An answer longer than this crate reads for its kind of request.
pub(crate) fn too_large() -> Error {
    server("Microsoft Graph sent an answer that is too large")
}

/// A delta page over the limit even at the smallest page size: an event in the calendar is
/// larger than this app reads. The same request gives the same page, so a retry cannot help.
pub(crate) fn page_too_large() -> Error {
    Error::Rejected("an item in this Outlook mailbox is too large for this app to read".into())
}

/// A `calendarView/delta` slice still over Exchange Online's FindCount limit at the smallest
/// slice or slice cap: the same request gives the same refusal, so a retry cannot help.
pub(crate) fn find_count_limit() -> Error {
    Error::Rejected(
        "a time slice of this Outlook calendar has too many events for Microsoft Graph to expand"
            .into(),
    )
}

/// A `calendarView/delta` delta or `$skiptoken` page hit Exchange Online's FindCount limit:
/// drop staged progress and sync again from the start.
pub(crate) fn find_count_expired() -> Error {
    Error::CursorExpired(
        "the calendar view passed Microsoft's item limit: sync again from the start".into(),
    )
}

/// A next or delta link that is not on Graph: the token never goes there.
pub(crate) fn foreign_link() -> Error {
    server("Microsoft Graph sent a link to another address")
}

/// A page link that came before in the same run: the run would never end.
pub(crate) fn link_loop() -> Error {
    server("Microsoft Graph sent the same page twice")
}

/// A 404 on the delta page of a folder that Graph still has: the page comes again.
pub(crate) fn folder_page_missing() -> Error {
    server("Microsoft Graph did not find a page of a folder it still has")
}

/// A 404 on a message's MIME without Graph's `ErrorItemNotFound`: the message is not known to
/// be gone, so a later try can work.
pub(crate) fn message_missing() -> Error {
    server("Microsoft Graph did not find a message it may still have")
}

/// A 3xx: the transport follows only same-origin redirects of reads, never one of a write.
pub(crate) fn moved() -> Error {
    Error::Rejected("Microsoft Graph sent a redirect this app does not follow".into())
}

pub(crate) fn rejected(message: &str) -> Error {
    Error::Rejected(message.into())
}

fn server(message: &str) -> Error {
    Error::Server {
        message: message.into(),
        retry_after: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(code: &str) -> Vec<u8> {
        format!(r#"{{"error":{{"code":"{code}","message":"Mailbox lina@example.com id AAMk"}}}}"#)
            .into_bytes()
    }

    #[test]
    fn access_denied_blocks_a_read_and_rejects_a_write() {
        let denied = body("ErrorAccessDenied");
        assert_eq!(
            from_status(StatusCode::FORBIDDEN, None, &denied, Asked::Read),
            Error::Blocked {
                reason: Blocked::AdminConsent,
                help: None,
            }
        );
        assert!(matches!(
            from_status(StatusCode::FORBIDDEN, None, &denied, Asked::Write),
            Error::Rejected(_)
        ));
        assert!(matches!(
            from_status(StatusCode::FORBIDDEN, None, &denied, Asked::Item),
            Error::Rejected(_)
        ));
        let consent = br#"{"error":{"code":"Forbidden","message":"AADSTS65001: consent"}}"#;
        assert_eq!(
            from_status(StatusCode::FORBIDDEN, None, consent, Asked::Write),
            Error::Blocked {
                reason: Blocked::AdminConsent,
                help: None,
            }
        );
    }

    #[test]
    fn only_a_delta_expires() {
        let gone = from_status(StatusCode::GONE, None, b"", Asked::Delta);
        assert!(matches!(gone, Error::CursorExpired(_)));
        let state = body("syncStateNotFound");
        let expired = from_status(StatusCode::BAD_REQUEST, None, &state, Asked::Delta);
        assert!(matches!(expired, Error::CursorExpired(_)));
        assert!(matches!(
            from_status(StatusCode::GONE, None, b"", Asked::Read),
            Error::NotFound(_)
        ));
        // Any other 400 to a delta is not an expiry (never "any 4xx", ADR 0016 D4).
        assert!(matches!(
            from_status(
                StatusCode::BAD_REQUEST,
                None,
                &body("ErrorInvalidRequest"),
                Asked::Delta
            ),
            Error::Rejected(_)
        ));
    }

    #[test]
    fn a_409_is_a_conflict_only_with_its_code() {
        assert!(is_conflict(StatusCode::PRECONDITION_FAILED, b""));
        assert!(is_conflict(
            StatusCode::CONFLICT,
            &body("ErrorIrresolvableConflict")
        ));
        assert!(!is_conflict(
            StatusCode::CONFLICT,
            &body("ErrorItemNotFound")
        ));
        assert!(!is_conflict(StatusCode::CONFLICT, b""));
    }

    #[test]
    fn find_count_limit_matches_only_a_server_error_with_its_code() {
        assert!(is_find_count_limit(
            StatusCode::INTERNAL_SERVER_ERROR,
            &body("ErrorExceededFindCountLimit")
        ));
        assert!(is_find_count_limit(
            StatusCode::INTERNAL_SERVER_ERROR,
            &body("errorexceededfindcountlimit")
        ));
        assert!(!is_find_count_limit(
            StatusCode::INTERNAL_SERVER_ERROR,
            &body("ErrorInternalServerError")
        ));
        assert!(!is_find_count_limit(
            StatusCode::BAD_REQUEST,
            &body("ErrorExceededFindCountLimit")
        ));
        assert!(!is_find_count_limit(StatusCode::INTERNAL_SERVER_ERROR, b""));

        let mut headers = HeaderMap::new();
        headers.insert("retry-after", "60".parse().unwrap());
        assert_eq!(
            busy(
                StatusCode::INTERNAL_SERVER_ERROR,
                &headers,
                &body("ErrorExceededFindCountLimit")
            ),
            None
        );
        assert_eq!(
            busy(
                StatusCode::INTERNAL_SERVER_ERROR,
                &headers,
                &body("ErrorInternalServerError")
            ),
            Some(60)
        );
        assert!(matches!(find_count_limit(), Error::Rejected(_)));
        assert!(matches!(find_count_expired(), Error::CursorExpired(_)));
    }

    #[test]
    fn the_text_names_the_code_but_never_the_message() {
        let text = from_status(
            StatusCode::NOT_FOUND,
            None,
            &body("ErrorItemNotFound"),
            Asked::Read,
        )
        .to_string();
        assert!(text.contains("ErrorItemNotFound"), "{text}");
        assert!(
            !text.contains("example.com") && !text.contains("AAMk"),
            "{text}"
        );
        let odd = format!(
            r#"{{"error":{{"code":"see https://x.example.com/{}"}}}}"#,
            "a"
        );
        let text =
            from_status(StatusCode::BAD_REQUEST, None, odd.as_bytes(), Asked::Read).to_string();
        assert!(!text.contains("example.com"), "{text}");
    }
}
