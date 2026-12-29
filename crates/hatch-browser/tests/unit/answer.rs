use super::*;
use serde_json::json;

const MAIN: &str = "F1";

fn sent(id: &str, kind: &str, method: &str) -> Value {
    json!({"method": "Network.requestWillBeSent", "params": {
        "requestId": id, "type": kind, "frameId": MAIN, "request": {"method": method}}})
}

fn answered(id: &str, status: u16) -> Value {
    json!({"method": "Network.responseReceived", "params": {
        "requestId": id, "frameId": MAIN, "response": {"status": status}}})
}

fn finished(id: &str) -> Value {
    json!({"method": "Network.loadingFinished", "params": {"requestId": id}})
}

fn stopped(id: &str, reason: &str) -> Value {
    json!({"method": "Network.loadingFailed", "params": {
        "requestId": id, "errorText": "net::ERR_BLOCKED_BY_RESPONSE", "blockedReason": reason}})
}

fn failed(id: &str, why: &str) -> Value {
    json!({"method": "Network.loadingFailed", "params": {"requestId": id, "errorText": why}})
}

fn page(what: &str) -> Value {
    json!({"method": format!("Page.{what}"), "params": {"frameId": MAIN}})
}

fn after(events: &[Value]) -> Exchange {
    with_filled(&[], events)
}

fn with_filled(filled: &[&str], events: &[Value]) -> Exchange {
    let filled: Vec<String> = filled.iter().map(|v| v.to_string()).collect();
    let mut exchange = Exchange::new(MAIN, &filled);
    for event in events {
        exchange.feed(event);
    }
    exchange
}

/// `(still waiting, in doubt)` after `events`.
fn state(events: &[Value]) -> (bool, bool) {
    let exchange = after(events);
    (exchange.waiting(), exchange.doubt().is_some())
}

fn joined(parts: &[&[Value]]) -> Vec<Value> {
    parts.concat()
}

#[test]
fn a_form_is_answered_by_the_document_it_loads() {
    let start = [page("frameStartedLoading"), sent("d", "Document", "POST")];
    let then = |more: &[Value]| state(&joined(&[&start, more]));
    let shown = [page("frameNavigated"), page("domContentEventFired"), page("loadEventFired")];
    assert_eq!(then(&[]), (true, true));
    assert_eq!(then(&[answered("d", 200)]), (true, true), "the page never came");
    assert_eq!(then(&joined(&[&[answered("d", 200)], &shown[..2]])), (true, false), "a picture is missing");
    for (status, doubt) in [(200, false), (422, false), (500, true), (504, true)] {
        assert_eq!(then(&joined(&[&[answered("d", status)], &shown])), (false, doubt), "{status}");
    }
    // The browser's own error page loads as well.
    assert_eq!(then(&joined(&[&[failed("d", "net::ERR_EMPTY_RESPONSE")], &shown])), (false, true));
    // Broken off in the middle of the answer.
    let cut = joined(&[&[answered("d", 200), failed("d", "net::ERR_CONNECTION_RESET")], &shown]);
    assert_eq!(then(&cut), (false, true));
    // Taken, with nothing to show for it: a download, or no content.
    assert_eq!(then(&[answered("d", 204), failed("d", "net::ERR_ABORTED")]), (false, false));
    // Sent on to another page, which has the last word.
    for (status, doubt) in [(200, false), (502, true)] {
        let redirected = joined(&[&[sent("d", "Document", "GET"), answered("d", status)], &shown]);
        assert_eq!(then(&redirected), (false, doubt), "{status}");
    }
}

/// What loaded before the click still counts for the old page.
#[test]
fn only_the_new_document_finishes_a_navigation() {
    let events = [page("frameStartedLoading"), page("domContentEventFired"), page("loadEventFired")];
    assert_eq!(state(&events), (true, true));
}

#[test]
fn a_script_is_answered_by_the_reply_to_its_request() {
    for kind in ["Fetch", "XHR"] {
        for method in ["POST", "PUT", "DELETE", "PATCH"] {
            let request = sent("r", kind, method);
            assert_eq!(state(std::slice::from_ref(&request)), (true, true), "{kind} {method}");
            for (status, doubt) in [(200, false), (409, false), (503, true)] {
                let events = [request.clone(), answered("r", status), finished("r")];
                assert_eq!(state(&events), (false, doubt), "{kind} {method} {status}");
            }
            let events = [request, failed("r", "net::ERR_CONNECTION_CLOSED")];
            assert_eq!(state(&events), (false, true), "{kind} {method}");
        }
    }
    // One good answer does not vouch for the other request.
    let events = [sent("a", "Fetch", "POST"), sent("b", "Fetch", "POST"), answered("a", 200), finished("a")];
    assert_eq!(state(&events), (true, true));
}

/// The status says how an answer begins, not that it came.
#[test]
fn an_answer_to_a_script_counts_once_it_is_whole() {
    let begun = |status: u16| vec![sent("r", "Fetch", "POST"), answered("r", status)];
    let then = |status: u16, event: Value| state(&[begun(status), vec![event]].concat());
    assert_eq!(state(&begun(200)), (true, true));
    assert_eq!(then(200, finished("r")), (false, false));
    for why in ["net::ERR_CONNECTION_RESET", "net::ERR_INCOMPLETE_CHUNKED_ENCODING", "net::ERR_ABORTED"] {
        assert_eq!(then(200, failed("r", why)), (false, true), "{why}");
    }
    // Nothing follows these.
    assert_eq!(state(&begun(204)), (false, false));
    // A failure of the site is one, however little of it came.
    assert_eq!(state(&begun(503)), (false, true));
    // Sent on, it is the last answer that has to be whole.
    let on = [begun(200), vec![finished("r"), sent("r", "Fetch", "GET"), answered("r", 200)]].concat();
    assert_eq!(state(&on), (true, true));
}

/// Stopped on its way out, a request changed nothing, but the page may try
/// another way. Stopped over what the site answered, or on from where it was
/// sent to first, it may have.
#[test]
fn a_block_after_the_request_left_settles_nothing() {
    let sent = || sent("r", "Fetch", "POST");
    for reason in ["csp", "mixed-content"] {
        let kept_here = after(&[sent(), stopped("r", reason)]);
        assert!(!kept_here.waiting() && !kept_here.answered(), "{reason}");
        assert!(kept_here.doubt().unwrap().contains("没有发出"), "{reason}");
        let on_the_way = after(&[sent(), sent(), stopped("r", reason)]);
        assert!(on_the_way.doubt().unwrap().contains("连接中断"), "{reason} after a redirect");
    }
    for reason in ["corp-not-same-origin", "coep-frame-resource-needs-coep-header", "other"] {
        assert_eq!(state(&[sent(), stopped("r", reason)]), (false, true), "{reason}");
        for status in [200, 503] {
            let events = [sent(), answered("r", status), stopped("r", reason)];
            assert_eq!(state(&events), (false, true), "{reason} {status}");
        }
    }
    let after_failure = after(&[sent(), answered("r", 503), stopped("r", "corp-not-same-origin")]);
    assert!(after_failure.doubt().unwrap().contains("503"));
}

/// The browser gives up a document for a download, for the next one, or
/// because the page was stopped, and says the same of each. It is in doubt
/// unless its answer was one to show nothing for, in whatever order the
/// events come.
#[test]
fn a_submitted_document_given_up_is_in_doubt() {
    let shown = |id: &str| {
        let mut event = page("frameNavigated");
        event["params"]["frame"] = json!({"id": MAIN, "loaderId": id});
        event
    };
    let loaded = [page("domContentEventFired"), page("loadEventFired")];
    let first = [page("frameStartedLoading"), sent("d", "Document", "POST"), answered("d", 200)];
    let aborted = failed("d", "net::ERR_ABORTED");
    let next = [sent("n", "Document", "GET"), answered("n", 200), shown("n")];

    // By itself, before it was shown or after.
    assert_eq!(state(&joined(&[&first, &[aborted.clone()]])), (false, true));
    assert!(after(&joined(&[&first, &[shown("d"), page("domContentEventFired"), aborted.clone()]])).doubt().is_some());
    // On the way to the next one, told of at any point.
    for was_shown in [false, true] {
        for at in 0..=next.len() {
            let before = if was_shown { vec![shown("d")] } else { vec![] };
            let events = joined(&[&first, &before, &next[..at], &[aborted.clone()], &next[at..], &loaded]);
            assert_eq!(state(&events), (false, true), "{was_shown} {at}");
        }
        // Its end not told of at all.
        let before = if was_shown { vec![shown("d")] } else { vec![] };
        assert_eq!(state(&joined(&[&first, &before, &next, &loaded])), (false, true), "{was_shown}");
    }
    // It came whole, and the page then went on.
    let whole = joined(&[&first, &[finished("d"), shown("d")], &next, &loaded]);
    assert_eq!(state(&whole), (false, false));
    // Told of as shown only after the next one was asked for.
    let late = joined(&[&first, &[finished("d")], &next[..1], &[shown("d")], &loaded]);
    assert_eq!(state(&late), (true, true), "the next one has yet to come");
}

/// What tells that there is nothing to show: the status, or that the answer
/// is a file. Then it was taken, also where the page goes on.
#[test]
fn a_submission_answered_by_no_page_is_done() {
    let aborted = failed("d", "net::ERR_ABORTED");
    let file = |status: u16, disposition: &str| {
        let mut event = answered("d", status);
        event["params"]["type"] = json!("Document");
        event["params"]["response"]["headers"] = json!({"content-disposition": disposition});
        event
    };
    let typed = |mime: &str| {
        let mut event = file(200, "");
        event["params"]["response"]["mimeType"] = json!(mime);
        event
    };
    let next = [
        sent("n", "Document", "GET"), answered("n", 200), page("frameNavigated"),
        page("domContentEventFired"), page("loadEventFired"),
    ];
    for (answer, doubt) in [
        (typed("application/octet-stream"), false),
        (typed("text/html"), true),
        (answered("d", 204), false),
        (file(200, "Attachment; filename=a.csv"), false),
        (file(200, "inline"), true),
        (file(504, "attachment"), true),
        (answered("d", 200), true),
    ] {
        let taken = [page("frameStartedLoading"), sent("d", "Document", "POST"), answer.clone(), aborted.clone()];
        assert_eq!(state(&taken), (false, doubt), "{answer}");
        assert_eq!(state(&joined(&[&taken, &next])), (false, doubt), "{answer}");
    }
    // A script reads a file like any other answer.
    let mut read = answered("r", 200);
    read["params"]["type"] = json!("Fetch");
    read["params"]["response"]["headers"] = json!({"Content-Disposition": "attachment"});
    let begun = [sent("r", "Fetch", "POST"), read];
    assert_eq!(state(&begun), (true, true));
    assert_eq!(state(&joined(&[&begun, &[failed("r", "net::ERR_ABORTED")]])), (false, true));
}

/// A download says where it comes from, not which request it answers: the
/// page, or a frame in it, may fetch a file from the same place meanwhile.
/// Wherever it is told of, it changes nothing.
#[test]
fn a_download_does_not_vouch_for_the_submission() {
    let url = "https://shop.example/submit";
    let with_url = |mut event: Value, what: &str| {
        event["params"][what]["url"] = json!(url);
        event
    };
    let start = [page("frameStartedLoading"), with_url(sent("d", "Document", "POST"), "request")];
    let reply = |status: u16| with_url(answered("d", status), "response");
    let shown = [page("frameNavigated"), page("domContentEventFired"), page("loadEventFired")];
    let next = [sent("n", "Document", "GET"), answered("n", 200)];
    let aborted = failed("d", "net::ERR_ABORTED");
    for events in [
        start.to_vec(),
        joined(&[&start, &[aborted.clone()]]),
        joined(&[&start, &[failed("d", "net::ERR_CONNECTION_RESET")], &shown]),
        joined(&[&start, &[reply(504)], &shown]),
        joined(&[&start, &[reply(200), aborted.clone()]]),
        joined(&[&start, &[reply(200), aborted.clone()], &next, &shown]),
        joined(&[&start, &[reply(200)], &shown[..1], &[aborted]]),
        // Taken, and that stands as well.
        joined(&[&start, &[reply(200)], &shown]),
    ] {
        let expected = state(&events);
        for frame in [MAIN, "F2"] {
            let begins = json!({"method": "Page.downloadWillBegin", "params": {"frameId": frame, "url": url}});
            for at in 0..=events.len() {
                let told = joined(&[&events[..at], std::slice::from_ref(&begins), &events[at..]]);
                assert_eq!(state(&told), expected, "{frame} {at} {events:?}");
            }
        }
    }
    assert_eq!(state(&start), (true, true));
    assert_eq!(state(&joined(&[&start, &[reply(504)], &shown])), (false, true));
}

/// Nothing seen is no proof of nothing sent: the page is still there.
#[test]
fn a_page_that_stays_without_submitting_is_in_doubt() {
    let nothing = after(&[]);
    assert!(!nothing.waiting() && !nothing.answered());
    assert!(nothing.doubt().unwrap().contains("没有看到"));
    let quiet = [
        sent("g", "Fetch", "GET"),
        sent("o", "Fetch", "OPTIONS"),
        sent("p", "Ping", "POST"),
        // A frame within the page loads its own document.
        json!({"method": "Network.requestWillBeSent", "params": {
            "requestId": "i", "type": "Document", "frameId": "F2", "request": {"method": "GET"}}}),
        json!({"method": "Page.frameStartedNavigating", "params": {
            "frameId": MAIN, "navigationType": "sameDocument"}}),
        failed("g", "net::ERR_FAILED"),
    ];
    let exchange = after(&quiet);
    assert!(!exchange.waiting() && !exchange.navigated() && !exchange.answered());
    assert!(exchange.doubt().unwrap().contains("没有看到"));
    // Gone to another page without a request, it cannot submit any more.
    let left = [page("frameStartedLoading"), sent("d", "Document", "GET"), answered("d", 200), page("frameNavigated"), page("loadEventFired")];
    assert_eq!(state(&joined(&[&quiet, &left])), (false, false));
}

/// The page that came as the answer goes on to another one by itself: that
/// one has to come too, and it is waited for.
#[test]
fn a_page_that_submits_on_is_followed() {
    let shown = [page("frameNavigated"), page("domContentEventFired"), page("loadEventFired")];
    let first = joined(&[&[page("frameStartedLoading"), sent("d", "Document", "POST"), answered("d", 200)], &shown]);
    assert_eq!(state(&first), (false, false));
    let then = |more: &[Value]| state(&joined(&[&first, &[sent("n", "Document", "POST")], more]));
    assert_eq!(then(&[]), (true, true));
    assert_eq!(then(&[answered("n", 200)]), (true, true), "the page shown is still the first");
    for (status, doubt) in [(200, false), (504, true)] {
        assert_eq!(then(&joined(&[&[answered("n", status)], &shown])), (false, doubt), "{status}");
    }
}

/// What a page sends before the submission, to check the input or to count
/// clicks, is not taken for it.
#[test]
fn only_a_request_with_what_was_filled_in_is_the_submission() {
    let carrying = |id: &str| {
        let mut event = sent(id, "Fetch", "POST");
        event["params"]["request"]["postData"] = json!("{\"item\": \"one lamp\"}");
        event
    };
    let on = |events: &[Value]| with_filled(&["one lamp"], events);
    let check = [sent("c", "Fetch", "POST"), answered("c", 200), finished("c")];
    let checked = on(&check);
    assert!(!checked.waiting() && !checked.answered());
    assert!(checked.doubt().unwrap().contains("没有带上"));

    let begun = on(&joined(&[&check, &[carrying("r")]]));
    assert!(begun.waiting() && begun.doubt().is_some());
    for (status, doubt) in [(200, false), (409, false), (504, true)] {
        let end = [carrying("r"), answered("r", status), finished("r")];
        let ended = on(&joined(&[&check, &end]));
        assert!(ended.answered() && !ended.waiting(), "{status}");
        assert_eq!(ended.doubt().is_some(), doubt, "{status}");
    }
}

/// Nothing tells whether what is sent beside the submission has a part in
/// it. It has to end well too, whichever is sent or ends first.
#[test]
fn what_is_sent_beside_the_submission_has_to_end_well() {
    let form = [carrying("r", "Fetch"), answered("r", 200), finished("r")];
    let other = sent("c", "Fetch", "POST");
    let ends = [
        (vec![answered("c", 200), finished("c")], false, false),
        (vec![answered("c", 204)], false, false),
        (vec![answered("c", 409), finished("c")], false, false),
        (vec![answered("c", 504)], false, true),
        (vec![failed("c", "net::ERR_CONNECTION_RESET")], false, true),
        (vec![failed("c", "net::ERR_BLOCKED_BY_CLIENT")], false, true),
        (vec![answered("c", 200)], true, true),
        (vec![], true, true),
    ];
    for (end, waiting, doubt) in ends {
        let mut early = vec![other.clone()];
        early.extend(end.clone());
        for events in [
            joined(&[std::slice::from_ref(&other), &form, &end]),
            joined(&[&form[..1], std::slice::from_ref(&other), &end, &form[1..]]),
            joined(&[&early, &form]),
            joined(&[&form, &early]),
        ] {
            let exchange = with_filled(&["one lamp"], &events);
            assert!(exchange.answered(), "{events:?}");
            assert_eq!((exchange.waiting(), exchange.doubt().is_some()), (waiting, doubt), "{events:?}");
        }
    }
}

/// `sendBeacon` asks for no answer. That none is seen says nothing, but a
/// failure does, and to send the form that way is no submission seen.
#[test]
fn a_beacon_counts_only_when_it_is_seen_to_fail() {
    let form = [carrying("r", "Fetch"), answered("r", 200), finished("r")];
    let beacon = sent("b", "Ping", "POST");
    for (end, doubt) in [
        (vec![], false),
        (vec![answered("b", 200)], false),
        (vec![failed("b", "net::ERR_ABORTED")], false),
        (vec![failed("b", "net::ERR_BLOCKED_BY_CLIENT")], false),
        (vec![answered("b", 503)], true),
        (vec![failed("b", "net::ERR_CONNECTION_RESET")], true),
    ] {
        let exchange = with_filled(&["one lamp"], &joined(&[std::slice::from_ref(&beacon), &form, &end]));
        assert!(!exchange.waiting(), "{end:?}");
        assert_eq!(exchange.doubt().is_some(), doubt, "{end:?}");
    }
    let alone = with_filled(&["one lamp"], &[carrying("b", "Ping"), answered("b", 200)]);
    assert!(!alone.answered() && alone.doubt().is_some());
}

/// The whole form goes to a draft, and only its number to what carries it
/// out. Nothing tells that a later request has no part in the submission.
#[test]
fn what_follows_the_filled_in_form_has_to_end_well_too() {
    let mut whole = sent("draft", "Fetch", "POST");
    whole["params"]["request"]["postData"] = json!("item=one+lamp");
    let draft = [whole, answered("draft", 200), finished("draft")];
    let then = |more: &[Value]| with_filled(&["one lamp"], &joined(&[&draft, more]));
    assert!(then(&[]).doubt().is_none());

    let last = sent("last", "XHR", "PUT");
    let pending = then(&[last.clone()]);
    assert!(pending.waiting() && pending.doubt().is_some());
    let begun = then(&[last.clone(), answered("last", 200)]);
    assert!(begun.waiting() && begun.doubt().is_some());
    let done = then(&[last.clone(), answered("last", 200), finished("last")]);
    assert!(!done.waiting() && done.doubt().is_none());
    for end in [
        answered("last", 504),
        failed("last", "net::ERR_CONNECTION_RESET"),
        failed("last", "net::ERR_BLOCKED_BY_CLIENT"),
    ] {
        let ended = then(&[last.clone(), end.clone()]);
        assert!(!ended.waiting() && ended.doubt().is_some(), "{end}");
    }
    // Going on to another page does not make up for it.
    let gone = [
        last, answered("last", 504), sent("d", "Document", "GET"), answered("d", 200),
        page("frameNavigated"), page("domContentEventFired"), page("loadEventFired"),
    ];
    assert!(then(&gone).doubt().unwrap().contains("504"));
}

fn carrying(id: &str, kind: &str) -> Value {
    let mut event = sent(id, kind, "POST");
    event["params"]["request"]["postData"] = json!("item=one+lamp");
    event
}

/// The end of a write that is unknown stays so, whatever is asked for and
/// answered after it, and whether or not that carries the same content.
#[test]
fn a_later_answer_does_not_settle_an_unknown_one() {
    let shown = [page("frameNavigated"), page("domContentEventFired"), page("loadEventFired")];
    let mut in_frame = sent("w", "Document", "POST");
    in_frame["params"]["frameId"] = json!("F2");
    // With the whole form, by the number of a draft, or in a form nobody
    // here can read.
    let draft = [carrying("p", "Fetch"), answered("p", 200), finished("p")];
    let writes = [
        vec![carrying("w", "Fetch")],
        joined(&[&draft, &[sent("w", "XHR", "POST")]]),
        joined(&[&draft, &[in_frame]]),
        vec![sent("w", "Fetch", "POST")],
    ];
    let ends = [answered("w", 504), failed("w", "net::ERR_CONNECTION_RESET")];
    let mut nexts = vec![vec![carrying("n", "Fetch"), answered("n", 200), finished("n")]];
    for document in [carrying("n", "Document"), sent("n", "Document", "POST"), sent("n", "Document", "GET")] {
        nexts.push(joined(&[&[document, answered("n", 200)], &shown]));
    }
    for write in &writes {
        for end in &ends {
            for next in &nexts {
                let events = joined(&[write, std::slice::from_ref(end), next]);
                // Also where nothing was filled in to tell requests by.
                for filled in [&["one lamp"][..], &[]] {
                    let exchange = with_filled(filled, &events);
                    assert!(!exchange.waiting(), "{filled:?} {events:?}");
                    assert!(exchange.doubt().is_some(), "{filled:?} {events:?}");
                }
            }
        }
    }
    // The page gives up on it before it ends.
    let gave_up = joined(&[&[carrying("w", "Fetch"), carrying("n", "Document"), answered("n", 200)], &shown]);
    assert!(with_filled(&["one lamp"], &gave_up).doubt().is_some());
}

/// The same where the form is submitted by loading its answer: what the page
/// was still sending is cut off, and nobody knows how far it came.
#[test]
fn what_a_loaded_form_cuts_off_is_in_doubt() {
    let shown = [page("frameNavigated"), page("domContentEventFired"), page("loadEventFired")];
    let form = carrying("d", "Document");
    for (kind, ends, doubt) in [
        ("Fetch", vec![answered("c", 200), finished("c")], false),
        ("Fetch", vec![failed("c", "net::ERR_ABORTED")], true),
        ("Fetch", vec![], true),
        ("Ping", vec![failed("c", "net::ERR_ABORTED")], false),
    ] {
        let other = sent("c", kind, "POST");
        for order in [[&other, &form], [&form, &other]] {
            let both: Vec<Value> = order.into_iter().cloned().collect();
            let events = joined(&[&both, &ends, &[answered("d", 200)], &shown]);
            for filled in [&["one lamp"][..], &[]] {
                let exchange = with_filled(filled, &events);
                assert!(!exchange.waiting(), "{filled:?} {events:?}");
                assert_eq!(exchange.doubt().is_some(), doubt, "{filled:?} {events:?}");
            }
        }
    }
}

/// A page counts its visitors, and so does the next one as it comes. The
/// first has to be answered; the other has no part in the submission.
#[test]
fn requests_around_an_answered_form_do_not_matter() {
    let events = [
        sent("count", "Fetch", "POST"),
        answered("count", 204),
        page("frameStartedLoading"),
        sent("d", "Document", "POST"),
        answered("d", 200),
        page("frameNavigated"),
        sent("next", "Fetch", "POST"),
        page("domContentEventFired"),
        page("loadEventFired"),
    ];
    assert_eq!(state(&events), (false, false));
    // Where the page itself submitted and then moved on, its request is.
    let moved_on = |status: u16| {
        [
            sent("r", "Fetch", "POST"),
            answered("r", status),
            finished("r"),
            page("frameStartedLoading"),
            sent("d", "Document", "GET"),
            answered("d", 200),
            page("frameNavigated"),
            page("loadEventFired"),
        ]
    };
    assert_eq!(state(&moved_on(201)), (false, false));
    assert_eq!(state(&moved_on(500)), (false, true));
    // It left without an answer, and none comes any more.
    let mut left = moved_on(201).to_vec();
    left.drain(1..3);
    assert_eq!(state(&left), (false, true));
}
