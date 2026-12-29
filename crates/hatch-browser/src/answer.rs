//! What a site answered to a submission, read from the events of the page
//! after the click.
//!
//! A form is submitted by loading its answer as the next document, or by a
//! script that sends a request and stays on the page. Either way the site
//! may have taken the submission although no usable answer came back, and
//! then nobody can say that it did or that it did not.
//!
//! A page that stays may also submit later than anyone looks, or send
//! something else first. So it has submitted only once a request that
//! carries what was filled in was answered; short of that, that nothing was
//! seen is no sign that nothing is submitted.
//!
//! Nor is that request known to be all of it. A page may take several steps,
//! before, beside or after it, and nothing tells a stock being reserved from
//! a visitor being counted. So everything the page sent since the click that
//! may change something has to end well. What became of one is never made
//! good by another, nor by a page that comes after it.

use crate::carried::carries;
use crate::cdp::method_of;
use serde_json::Value;

#[derive(Clone, Debug, PartialEq)]
enum End {
    /// The answer began, with this status.
    Answered(u16),
    /// It was sent, or may have been, and broke off.
    Broken(String),
    /// The destination policy stopped it; it never left.
    Blocked,
}

#[derive(Clone, Debug)]
struct Request {
    id: String,
    /// By its method it may change something.
    writes: bool,
    /// It carries what was filled in.
    carries: bool,
    /// The page asked for no answer (`sendBeacon`), so none is waited for
    /// and only a failure seen counts.
    no_reply: bool,
    end: Option<End>,
    /// The answer came to its end, or the whole of the page was read.
    whole: bool,
    /// The browser gave it up, for whatever reason: it does not say.
    given_up: bool,
    /// The answer is a file to keep.
    download: bool,
    /// An earlier hop answered it by sending it on.
    redirected: bool,
}

impl Request {
    fn doubt(&self) -> Option<String> {
        match &self.end {
            Some(End::Answered(..500)) if self.no_page() => None,
            None | Some(End::Answered(..500)) if self.given_up => Some("连接中断，答复没有收全".into()),
            None => Some("网站没有答复".into()),
            Some(End::Answered(status @ 500..)) => Some(format!("网站返回 HTTP {status}")),
            Some(End::Broken(why)) => Some(format!("连接中断（{why}）")),
            Some(End::Blocked) => Some("请求被拦截，没有发出".into()),
            Some(End::Answered(_)) => None,
        }
    }

    /// By its answer, no page comes of it, so the browser gives it up as a
    /// document. Only this tells that from one that was cut off: the events
    /// of a download do not say which request it answers.
    fn no_page(&self) -> bool {
        self.download || matches!(self.end, Some(End::Answered(204 | 205)))
    }

    /// Why the result is in doubt, for one whose answer no page still shows:
    /// the answer itself has to have come whole.
    fn doubt_of_rest(&self) -> Option<String> {
        if self.no_reply {
            return self.doubt().filter(|_| self.failed());
        }
        self.doubt().or_else(|| self.unfinished().then(|| "网站的答复没有收全".into()))
    }

    /// It was seen to fail, which being given up with the page is not.
    fn failed(&self) -> bool {
        matches!(self.end, Some(End::Answered(500..) | End::Broken(_)))
    }

    /// What is still to come may decide it.
    fn unfinished(&self) -> bool {
        match self.end {
            _ if self.no_reply || self.given_up || self.no_page() => false,
            None => true,
            // These have nothing after the status.
            Some(End::Answered(status)) => !self.whole && status < 500 && status != 304,
            Some(End::Broken(_) | End::Blocked) => false,
        }
    }

    /// It broke off with `error`, or was stopped for `blocked`.
    fn fail(&mut self, error: &str, blocked: &str) {
        // Other reasons concern what the site answered.
        let kept_here = error.contains("BLOCKED_BY_CLIENT")
            || matches!(blocked, "csp" | "mixed-content" | "inspector" | "subresource-filter");
        match self.end {
            // How the site failed is known.
            Some(End::Answered(500..)) => {}
            None if kept_here && !self.redirected => self.end = Some(End::Blocked),
            _ if blocked.is_empty() && error.contains("ERR_ABORTED") => self.given_up = true,
            _ => self.end = Some(End::Broken([error, blocked].join(" ").trim().to_string())),
        }
    }
}

/// The exchange with the site since the click, fed with events in order.
#[derive(Debug, Default)]
pub struct Exchange {
    main_frame: String,
    /// What was filled in on the page.
    filled: Vec<String>,
    /// The page began to load another document, which then took its place.
    started: bool,
    left: bool,
    /// The same for the last document asked for: the new one may go on to
    /// another by itself.
    committed: bool,
    /// It can be read, or has loaded altogether.
    readable: bool,
    loaded: bool,
    documents: Vec<Request>,
    /// Requests that may change something, sent by the page and not the one
    /// after it.
    sent_by_page: Vec<Request>,
}

fn text<'a>(event: &'a Value, path: &str) -> &'a str {
    event.pointer(path).and_then(Value::as_str).unwrap_or("")
}

/// The site answers a document with a file to keep: it says so, or gives a
/// type no browser shows. To a script the same means nothing: it reads the
/// answer itself.
fn is_file(event: &Value) -> bool {
    if text(event, "/params/type") != "Document" {
        return false;
    }
    if text(event, "/params/response/mimeType").eq_ignore_ascii_case("application/octet-stream") {
        return true;
    }
    let headers = event.pointer("/params/response/headers").and_then(Value::as_object);
    headers.into_iter().flatten().any(|(name, value)| {
        let value = value.as_str().unwrap_or("").trim_start().to_ascii_lowercase();
        name.eq_ignore_ascii_case("content-disposition") && value.starts_with("attachment")
    })
}

impl Exchange {
    pub fn new(main_frame: &str, filled: &[String]) -> Exchange {
        Exchange { main_frame: main_frame.to_string(), filled: filled.to_vec(), ..Default::default() }
    }

    fn in_main_frame(&self, event: &Value) -> bool {
        let frame = match text(event, "/params/frameId") {
            "" => text(event, "/params/frame/id"),
            frame => frame,
        };
        frame.is_empty() || frame == self.main_frame
    }

    fn request(&mut self, event: &Value) -> Option<&mut Request> {
        let id = text(event, "/params/requestId");
        self.documents.iter_mut().chain(&mut self.sent_by_page).rev().find(|r| r.id == id)
    }

    /// Take in the next event. Whether it changed anything here.
    pub fn feed(&mut self, event: &Value) -> bool {
        match method_of(event) {
            // Within the document nothing is loaded.
            "Page.frameStartedNavigating" if text(event, "/params/navigationType").ends_with("ameDocument") => false,
            "Page.frameRequestedNavigation" | "Page.frameStartedNavigating" | "Page.frameStartedLoading"
                if self.in_main_frame(event) =>
            {
                !std::mem::replace(&mut self.started, true)
            }
            "Page.frameNavigated" if self.in_main_frame(event) => {
                self.started = true;
                self.left = true;
                // It may be told of only after the next one was asked for.
                let loader = text(event, "/params/frame/loaderId");
                let last = self.documents.len().saturating_sub(1);
                self.committed |= self.documents.iter().position(|d| d.id == loader).is_none_or(|at| at == last);
                true
            }
            "Page.domContentEventFired" if self.committed => {
                self.readable = true;
                if let Some(document) = self.documents.last_mut() {
                    document.whole = true;
                }
                true
            }
            "Page.loadEventFired" if self.committed => {
                self.loaded = true;
                true
            }
            "Network.requestWillBeSent" => self.sent(event),
            "Network.responseReceived" => {
                let status = event.pointer("/params/response/status").and_then(Value::as_f64).unwrap_or(0.0) as u16;
                let Some(request) = self.request(event) else { return false };
                request.end = Some(End::Answered(status));
                request.download = is_file(event);
                true
            }
            "Network.loadingFinished" => self.request(event).map(|r| r.whole = true).is_some(),
            "Network.loadingFailed" => {
                let Some(request) = self.request(event) else { return false };
                request.fail(text(event, "/params/errorText"), text(event, "/params/blockedReason"));
                true
            }
            _ => false,
        }
    }

    fn sent(&mut self, event: &Value) -> bool {
        if let Some(request) = self.request(event) {
            // Redirected: the answer is that of the last hop.
            request.end = None;
            request.whole = false;
            request.redirected = true;
            return true;
        }
        let kind = text(event, "/params/type");
        let request = Request {
            id: text(event, "/params/requestId").to_string(),
            writes: !matches!(text(event, "/params/request/method"), "GET" | "HEAD" | "OPTIONS" | ""),
            carries: event.pointer("/params/request").is_some_and(|request| carries(request, &self.filled)),
            no_reply: kind == "Ping",
            end: None,
            whole: false,
            given_up: false,
            download: false,
            redirected: false,
        };
        match kind {
            "Document" if self.in_main_frame(event) => {
                self.documents.push(request);
                (self.committed, self.readable, self.loaded) = (false, false, false);
            }
            // A page may also submit by a frame within it.
            "XHR" | "Fetch" | "Ping" | "Document" if request.writes && !self.left => self.sent_by_page.push(request),
            _ => return false,
        }
        true
    }

    pub fn navigated(&self) -> bool {
        self.started
    }

    fn page_done(&self) -> bool {
        self.loaded || self.documents.last().is_some_and(|d| d.given_up || d.no_page())
    }

    /// The page submitted by itself, and something came of it.
    pub fn answered(&self) -> bool {
        self.sent_by_page.iter().any(|r| r.carries && !r.no_reply && !matches!(r.end, None | Some(End::Blocked)))
    }

    /// An answer, or the rest of it, is still to come. Once the page is gone
    /// none comes for what it had sent.
    pub fn waiting(&self) -> bool {
        if self.started && !self.page_done() {
            return true;
        }
        !self.left && self.sent_by_page.iter().any(Request::unfinished)
    }

    /// Why it cannot be said whether the site took the submission; `None`
    /// when its answer came, or the page is gone without having submitted.
    pub fn doubt(&self) -> Option<String> {
        let last = self.documents.len().saturating_sub(1);
        // One that was left has to have come whole; how far the last one came
        // the page tells.
        let by_document = self.documents.iter().enumerate().find_map(|(i, d)| match i == last {
            true => d.doubt(),
            false => d.doubt_of_rest().filter(|_| d.writes),
        });
        if by_document.is_some() {
            return by_document;
        }
        if self.started && !self.page_done() && !self.readable {
            return Some("之后的页面没有加载完成".into());
        }
        if let Some(why) = self.sent_by_page.iter().find_map(Request::doubt_of_rest) {
            return Some(why);
        }
        if self.answered() || self.started {
            return None;
        }
        // It is still there, and may submit yet.
        let why = if self.sent_by_page.iter().all(|r| r.no_reply) {
            "没有看到页面发出提交请求"
        } else {
            "页面发出的请求没有带上填写的内容，看不出是不是提交"
        };
        Some(why.into())
    }
}

#[cfg(test)]
#[path = "../tests/unit/answer.rs"]
mod tests;
