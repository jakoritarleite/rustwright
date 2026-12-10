//! Pop-ups: the page that opens one goes on working, and the one it opened is
//! a page like any other.

use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use rustwright::{
    chromium, ActionOptions, Browser, CloseOptions, ConnectOptions, EventReceiver, GotoOptions,
    LaunchOptions, Page, PageEvent, ScreenshotOptions,
};
use serde_json::{json, Value};

const PATIENCE: Duration = Duration::from_secs(10);

const OPENER: &str = r#"<!doctype html><title>opener</title>
<style>button, a { display: inline-block; width: 90px; height: 30px; }</style>
<button id="alive" onclick="globalThis.clicks = (globalThis.clicks || 0) + 1">alive</button>
<button id="url" onclick="popup = window.open('/popup')">url</button>
<button id="window" onclick="popup = window.open('/popup', 'named', 'width=400,height=300')">window</button>
<button id="cross" onclick="popup = window.open(location.origin.replace('127.0.0.1', 'localhost') + '/popup')">cross</button>
<button id="no-opener" onclick="window.open('/popup', '_blank', 'noopener')">no opener</button>
<button id="blank" onclick="
  popup = window.open('about:blank');
  popup.document.write('<title>popup</title><p>written</p>');
  popup.document.close()">blank</button>
<button id="later" onclick="popup = window.open(''); popup.location = '/popup'">later</button>
<button id="several" onclick="window.open('/popup?1'); window.open('/popup?2'); window.open('/popup?3')">several</button>
<button id="closing" onclick="popup = window.open('/closing')">closing</button>
<button id="sign-in" onclick="popup = window.open('/sign-in', 'sign-in', 'width=400,height=300')">sign in</button>
<button id="alerting" onclick="popup = window.open('/alerting')">alerting</button>
<a id="link" target="_blank" href="/popup">link</a>
<a id="link-opener" target="_blank" rel="opener" href="/popup">link</a>
<script>
  let popup;
  addEventListener('message', event => {
    globalThis.token = event.data;
    event.source.postMessage('thanks', '*');
  });
</script>"#;

const SIGN_IN: &str = r#"<!doctype html><title>popup</title>
<button id="allow" onclick="opener.postMessage('token', '*')">allow</button>
<script>addEventListener('message', () => window.close())</script>"#;

const FRAMED: &str = r#"<!doctype html><title>framed</title><body><script>
  const frame = document.createElement('iframe');
  frame.src = location.origin.replace('127.0.0.1', 'localhost') + '/frame';
  document.body.append(frame);
</script>"#;

const FRAME: &str = r#"<!doctype html><style>html { height: 100% }</style><script>
  onclick = () => window.open('/sign-in');
  onmessage = event => event.source.postMessage('thanks', '*');
</script>"#;

/// Opens one of its own while it still loads.
const NESTED: &str = r#"<!doctype html><title>nested</title>
<script>window.open('/asking' + location.search)</script>"#;

/// Opens one of its own when told to.
const NESTING: &str = r#"<!doctype html><title>popup</title>
<button id="open" onclick="window.open('/asking' + location.search, 'nested')">open</button>"#;

/// Opens one of its own, and goes.
const LEAVING: &str = r#"<!doctype html><title>leaving</title>
<script>window.open('/asking' + location.search); window.close()</script>"#;

/// Elsewhere, with a frame back here that opens one while it still loads.
const BOUNCING: &str = r#"<!doctype html><title>bouncing</title><body><script>
  const frame = document.createElement('iframe');
  frame.src = location.origin.replace('localhost', '127.0.0.1') + '/nested' + location.search;
  document.body.append(frame);
</script>"#;

const HANGING: &str = r#"<!doctype html><title>hanging</title>
<script>setTimeout(() => { for (;;); }, 500)</script>"#;

/// Asks what its address says to, either at once or a while later.
const ASKING: &str = r#"<!doctype html><title>asking</title>
<button id="activate">activate</button>
<script>
  const [what, after] = location.search.slice(1).split('&');
  const ask = {
    alert: () => alert('hello'),
    confirm: () => confirm('hello'),
    prompt: () => prompt('hello'),
    print: () => print(),
    beforeunload: () => addEventListener('beforeunload', event => event.preventDefault()),
  }[what];
  if (after) setTimeout(ask, after); else ask();
</script>"#;

/// A request's path and the user agent it came from.
type Requests = Arc<Mutex<Vec<(String, String)>>>;

fn serve(mut stream: TcpStream, requests: &Requests) {
    let mut bytes = [0_u8; 8192];
    let read = stream.read(&mut bytes).unwrap_or(0);
    let request = String::from_utf8_lossy(&bytes[..read]).into_owned();
    let Some(target) = request.split_whitespace().nth(1) else {
        return;
    };
    let user_agent = request
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(": ")?;
            name.eq_ignore_ascii_case("user-agent").then_some(value)
        })
        .unwrap_or_default();
    requests
        .lock()
        .unwrap()
        .push((target.to_string(), user_agent.to_string()));
    // A proxy is asked for a whole URL.
    let path = match target.strip_prefix("http://") {
        Some(rest) => rest.find('/').map_or("/", |start| &rest[start..]),
        None => target,
    };
    let body = match path.split('?').next().unwrap_or(path) {
        "/opener" => OPENER,
        "/sign-in" => SIGN_IN,
        "/closing" => "<!doctype html><title>popup</title><script>window.close()</script>",
        "/alerting" => "<!doctype html><title>popup</title><script>alert('hello')</script>",
        "/nested" => NESTED,
        "/nesting" => NESTING,
        "/leaving" => LEAVING,
        "/bouncing" => BOUNCING,
        "/hanging" => HANGING,
        "/asking" => ASKING,
        "/framed" => FRAMED,
        "/frame" => FRAME,
        _ => {
            "<!doctype html><title>popup</title><script>
            globalThis.webdriverAtStart = navigator.webdriver;
          </script>"
        }
    };
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

fn start_server() -> (SocketAddr, Requests) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let addr = listener.local_addr().expect("fixture server address");
    let requests = Requests::default();
    let seen = Arc::clone(&requests);
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let seen = Arc::clone(&seen);
            thread::spawn(move || serve(stream, &seen));
        }
    });
    (addr, requests)
}

fn launch(options: LaunchOptions) -> Option<Browser> {
    if chromium().executable_path().is_none() {
        eprintln!("skipping pop-up test: Chromium executable unavailable");
        return None;
    }
    std::env::set_var("RUSTWRIGHT_CHECK_LOCK_ORDER", "1");
    Some(chromium().launch(options).expect("launch browser"))
}

fn open(browser: &Browser, url: &str) -> (Page, EventReceiver) {
    let page = browser.new_page().expect("new page");
    let events = page.events();
    page.goto(url, GotoOptions::default().timeout(10_000.0))
        .expect("open page");
    (page, events)
}

fn quick() -> ActionOptions {
    ActionOptions::timeout(5_000.0)
}

fn evaluate(page: &Page, expression: &str) -> Value {
    page.evaluate(expression, None, quick())
        .unwrap_or_else(|error| panic!("evaluate {expression}: {error}"))
}

#[track_caller]
fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !done() {
        assert!(Instant::now() < deadline, "{what} never happened");
        thread::sleep(Duration::from_millis(25));
    }
}

#[track_caller]
fn next_popup(events: &EventReceiver) -> Page {
    let deadline = Instant::now() + PATIENCE;
    while let Some(event) = events.recv_timeout(deadline.saturating_duration_since(Instant::now()))
    {
        if let PageEvent::Popup { page } = event {
            return page;
        }
    }
    panic!("no pop-up was reported");
}

#[track_caller]
fn assert_works(page: &Page, when: &str) {
    let clicks = evaluate(page, "globalThis.clicks || 0").as_u64().unwrap();
    page.click("#alive", quick())
        .unwrap_or_else(|error| panic!("click {when}: {error}"));
    assert_eq!(evaluate(page, "globalThis.clicks"), clicks + 1, "{when}");
    assert_eq!(
        evaluate(
            page,
            "new Promise(done => requestAnimationFrame(() => done(document.visibilityState)))"
        ),
        "visible",
        "{when}"
    );
    page.screenshot(ScreenshotOptions::default())
        .unwrap_or_else(|error| panic!("screenshot {when}: {error}"));
}

#[test]
fn every_kind_of_popup_opens_and_leaves_its_opener_working() {
    let Some(browser) = launch(LaunchOptions::default()) else {
        return;
    };
    let (addr, requests) = start_server();
    let (opener, events) = open(&browser, &format!("http://{addr}/opener"));
    let pages = browser.pages().expect("list pages").len();

    for (kind, has_opener) in [
        ("url", true),
        ("window", true),
        ("cross", true),
        ("no-opener", false),
        ("blank", true),
        ("later", true),
        ("link", false),
        ("link-opener", true),
    ] {
        requests.lock().unwrap().clear();
        opener
            .click(&format!("#{kind}"), quick())
            .unwrap_or_else(|error| panic!("open {kind}: {error}"));
        let popup = next_popup(&events);
        wait_for(&format!("{kind} loading"), || {
            popup.title(quick()).is_ok_and(|title| title == "popup")
        });
        assert_eq!(
            evaluate(&popup, "!!window.opener"),
            json!(has_opener),
            "{kind}"
        );
        if kind == "blank" {
            assert_eq!(
                popup.inner_text("p").expect("written text").as_deref(),
                Some("written")
            );
        } else {
            // Set up before it asked for anything, and before it ran anything.
            let first = requests
                .lock()
                .unwrap()
                .iter()
                .find(|(path, _)| path == "/popup")
                .cloned()
                .unwrap_or_else(|| panic!("{kind} was never asked for"));
            assert!(!first.1.contains("Headless"), "{kind}: {}", first.1);
            assert_ne!(evaluate(&popup, "webdriverAtStart"), true, "{kind}");
        }
        let closed = popup.events();
        assert_works(&opener, &format!("while {kind} is open"));
        assert_eq!(browser.pages().expect("list pages").len(), pages + 1);

        popup.close(CloseOptions::default()).expect("close pop-up");
        let closes = std::iter::from_fn(|| closed.recv_timeout(PATIENCE))
            .any(|event| matches!(event, PageEvent::Closed));
        assert!(closes, "{kind} was never reported closed");
        assert_works(&opener, &format!("after {kind} closes"));
        assert_eq!(browser.pages().expect("list pages").len(), pages);
    }
    browser.close().expect("close browser");
}

#[test]
fn a_popup_signs_in_to_its_opener_and_closes_itself() {
    let Some(browser) = launch(LaunchOptions::default()) else {
        return;
    };
    let (addr, _) = start_server();
    let (opener, events) = open(&browser, &format!("http://{addr}/opener"));

    opener.click("#sign-in", quick()).expect("open sign-in");
    let popup = next_popup(&events);
    let popup_events = popup.events();
    popup.click("#allow", quick()).expect("allow");
    wait_for("the pop-up's message", || {
        evaluate(&opener, "globalThis.token || null") == "token"
    });
    let closes = std::iter::from_fn(|| popup_events.recv_timeout(PATIENCE))
        .any(|event| matches!(event, PageEvent::Closed));
    assert!(closes, "the pop-up was never reported closed");
    wait_for("the opener seeing it closed", || {
        evaluate(&opener, "popup.closed") == true
    });
    assert_works(&opener, "after signing in");
    browser.close().expect("close browser");
}

#[test]
fn popups_opened_at_once_are_each_reported() {
    let Some(browser) = launch(LaunchOptions::default()) else {
        return;
    };
    let (addr, _) = start_server();
    let (opener, events) = open(&browser, &format!("http://{addr}/opener"));

    opener.click("#several", quick()).expect("open several");
    let popups = [(); 3].map(|()| next_popup(&events));
    let mut urls = popups.each_ref().map(|popup| {
        wait_for("a pop-up loading", || {
            popup.title(quick()).is_ok_and(|title| title == "popup")
        });
        popup.url()
    });
    urls.sort();
    assert_eq!(
        urls,
        [1, 2, 3].map(|index| format!("http://{addr}/popup?{index}"))
    );
    assert_works(&opener, "while several are open");
    browser.close().expect("close browser");
}

#[test]
fn a_popup_that_closes_at_once_leaves_its_opener_working() {
    let Some(browser) = launch(LaunchOptions::default()) else {
        return;
    };
    let (addr, _) = start_server();
    let (opener, _events) = open(&browser, &format!("http://{addr}/opener"));
    let pages = browser.pages().expect("list pages").len();

    for _ in 0..5 {
        opener.click("#closing", quick()).expect("open pop-up");
        wait_for("the pop-up closing", || {
            evaluate(&opener, "popup.closed") == true
        });
        assert_works(&opener, "after one closes at once");
    }
    assert_eq!(browser.pages().expect("list pages").len(), pages);
    browser.close().expect("close browser");
}

#[test]
fn a_popup_opened_by_a_frame_in_another_process_is_its_pages() {
    let Some(browser) = launch(LaunchOptions::default()) else {
        return;
    };
    let (addr, _) = start_server();
    let (page, events) = open(&browser, &format!("http://{addr}/framed"));

    page.click_in_frame("iframe", "html", quick())
        .expect("click in frame");
    let popup = next_popup(&events);
    popup.click("#allow", quick()).expect("allow");
    wait_for("the pop-up closing", || {
        browser
            .pages()
            .expect("list pages")
            .iter()
            .all(|page| page.target_id() != popup.target_id())
    });
    assert_eq!(evaluate(&page, "document.title"), "framed");
    browser.close().expect("close browser");
}

#[test]
fn a_popups_dialog_waits_only_for_somebody_who_listens() {
    let Some(browser) = launch(LaunchOptions::default()) else {
        return;
    };
    let (addr, _) = start_server();
    let (opener, events) = open(&browser, &format!("http://{addr}/opener"));

    // It shares its opener's process, so its dialog holds both up.
    opener.click("#alerting", quick()).expect("open pop-up");
    let popup = next_popup(&events);
    assert_works(&opener, "with nobody listening to its pop-up");

    let popup_events = popup.events();
    let asking = popup.clone();
    let asked = thread::spawn(move || evaluate(&asking, "confirm('sure?')"));
    let dialog = std::iter::from_fn(|| popup_events.recv_timeout(PATIENCE))
        .find_map(|event| match event {
            PageEvent::Dialog {
                message, dialog, ..
            } if message == "sure?" => Some(dialog),
            _ => None,
        })
        .expect("the pop-up's dialog");
    dialog.accept(None).expect("accept dialog");
    assert_eq!(asked.join().expect("confirm"), true);
    browser.close().expect("close browser");
}

#[test]
fn a_popups_dialog_is_answered_once_nobody_listens() {
    let Some(browser) = launch(LaunchOptions::default()) else {
        return;
    };
    let (addr, _) = start_server();
    let (opener, events) = open(&browser, &format!("http://{addr}/opener"));
    evaluate(&opener, "void window.open('/asking?alert&1000')");
    let popup = next_popup(&events);
    let popup_events = popup.events();
    let asked = std::iter::from_fn(|| popup_events.recv_timeout(PATIENCE))
        .any(|event| matches!(event, PageEvent::Dialog { .. }));
    assert!(asked, "the pop-up never asked");
    thread::sleep(Duration::from_millis(300));
    drop(popup_events);
    assert_works(&opener, "once nobody listens to its pop-up");
    browser.close().expect("close browser");
}

#[test]
fn a_popup_goes_through_the_proxy_from_its_first_request() {
    let (proxy, requests) = start_server();
    let mut options = LaunchOptions::default();
    for arg in [
        format!("--proxy-server=http://{proxy}"),
        "--proxy-bypass-list=<-loopback>".to_string(),
    ] {
        options = options.arg(arg);
    }
    let Some(browser) = launch(options) else {
        return;
    };
    // Where nothing listens: only the proxy can have answered.
    let unused = TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .expect("unused address");
    let (opener, events) = open(&browser, &format!("http://{unused}/opener"));
    for kind in [
        "url",
        "window",
        "cross",
        "no-opener",
        "later",
        "link",
        "link-opener",
    ] {
        requests.lock().unwrap().clear();
        opener.click(&format!("#{kind}"), quick()).expect(kind);
        let popup = next_popup(&events);
        wait_for(&format!("{kind} loading"), || {
            popup.title(quick()).is_ok_and(|title| title == "popup")
        });
        let host = if kind == "cross" {
            format!("localhost:{}", unused.port())
        } else {
            unused.to_string()
        };
        assert!(
            requests
                .lock()
                .unwrap()
                .iter()
                .any(|(target, _)| *target == format!("http://{host}/popup")),
            "{kind} went around the proxy"
        );
        popup.close(CloseOptions::default()).expect("close pop-up");
    }
    browser.close().expect("close browser");
}

#[test]
fn another_connection_opens_pages_as_before() {
    let Some(browser) = launch(LaunchOptions::default()) else {
        return;
    };
    let (addr, _) = start_server();
    let other = chromium()
        .connect_over_cdp(ConnectOptions::new(browser.ws_endpoint()))
        .expect("connect");
    let (opener, events) = open(&other, &format!("http://{addr}/opener"));
    // Both connections hold it, and both let it go on.
    opener.click("#url", quick()).expect("open pop-up");
    let popup = next_popup(&events);
    wait_for("the pop-up loading", || {
        popup.title(quick()).is_ok_and(|title| title == "popup")
    });
    assert_works(&opener, "over the other connection");
    other.close().expect("disconnect");
    browser.close().expect("close browser");
}

/// Whatever the pop-up's page does, the page that led to it goes on working.
fn assert_never_holds_up(expression: impl Fn(&str) -> String) {
    let Some(browser) = launch(LaunchOptions::default()) else {
        return;
    };
    let (addr, _) = start_server();
    for kind in ["alert", "confirm", "prompt", "print"] {
        let (opener, _events) = open(&browser, &format!("http://{addr}/opener"));
        evaluate(&opener, &format!("void {}", expression(kind)));
        assert_works(&opener, &format!("at once, with {kind}"));
        thread::sleep(Duration::from_millis(1_500));
        assert_works(&opener, &format!("a while after {kind}"));
    }
    browser.close().expect("close browser");
}

#[test]
fn a_popup_of_one_still_loading_does_not_hold_up_the_first_page() {
    assert_never_holds_up(|kind| format!("window.open('/nested?{kind}')"));
}

#[test]
fn a_popup_of_one_that_closes_at_once_does_not_hold_up_the_first_page() {
    assert_never_holds_up(|kind| format!("window.open('/leaving?{kind}&700')"));
}

#[test]
fn a_popup_of_a_frame_in_another_does_not_hold_up_the_first_page() {
    assert_never_holds_up(|kind| {
        format!(
            "window.open(location.origin.replace('127.0.0.1', 'localhost') + '/bouncing?{kind}')"
        )
    });
}

#[test]
fn a_popup_of_one_that_closed_is_of_the_first_page() {
    let Some(browser) = launch(LaunchOptions::default()) else {
        return;
    };
    let (addr, _) = start_server();
    for kind in ["alert", "confirm", "prompt", "print"] {
        let (opener, events) = open(&browser, &format!("http://{addr}/opener"));
        evaluate(
            &opener,
            &format!("void window.open('/nesting?{kind}&1500')"),
        );
        let popup = next_popup(&events);
        popup.click("#open", quick()).expect("open from pop-up");
        thread::sleep(Duration::from_millis(500));
        popup.close(CloseOptions::default()).expect("close pop-up");
        drop(popup);
        // Nobody was there to be told of it before.
        let left = next_popup(&events);
        assert_works(&opener, &format!("before {kind}"));
        thread::sleep(Duration::from_secs(2));
        assert_works(&opener, &format!("after {kind}"));
        assert_eq!(evaluate(&left, "document.title"), "asking", "{kind}");
        left.close(CloseOptions::default()).expect("close pop-up");
    }
    browser.close().expect("close browser");
}

#[test]
fn a_popup_nobody_has_may_ask_before_it_goes() {
    let Some(browser) = launch(LaunchOptions::default()) else {
        return;
    };
    let (addr, _) = start_server();
    let (opener, events) = open(&browser, &format!("http://{addr}/opener"));
    evaluate(
        &opener,
        "void window.open('/asking?beforeunload', 'asking')",
    );
    let popup = next_popup(&events);
    // Chromium has no page ask that was never touched.
    popup.click("#activate", quick()).expect("touch pop-up");
    drop(popup);
    evaluate(&opener, "void (popup = window.open('/popup', 'asking'))");
    assert_works(&opener, "as it asks");
    wait_for("the pop-up going", || {
        evaluate(&opener, "popup.document.title") == "popup"
    });
    evaluate(&opener, "void popup.close()");
    assert_works(&opener, "after it goes");
    browser.close().expect("close browser");
}

#[test]
fn a_popup_of_a_page_another_connection_has_is_left_to_it() {
    let Some(browser) = launch(LaunchOptions::default()) else {
        return;
    };
    let (addr, _) = start_server();
    let other = chromium()
        .connect_over_cdp(ConnectOptions::new(browser.ws_endpoint()))
        .expect("connect");
    let (opener, events) = open(&other, &format!("http://{addr}/opener"));
    evaluate(&opener, "void (popup = window.open('/asking?alert&1000'))");
    let popup = next_popup(&events).events();
    let dialog = std::iter::from_fn(|| popup.recv_timeout(PATIENCE))
        .find_map(|event| match event {
            PageEvent::Dialog { dialog, .. } => Some(dialog),
            _ => None,
        })
        .expect("the pop-up's dialog");
    thread::sleep(Duration::from_secs(1));
    dialog.accept(None).expect("still there to accept");
    assert_works(&opener, "once it is answered");
    other.close().expect("disconnect");
    browser.close().expect("close browser");
}

#[test]
fn a_popup_that_hangs_can_be_closed() {
    let Some(browser) = launch(LaunchOptions::default()) else {
        return;
    };
    let (addr, _) = start_server();
    let (opener, events) = open(&browser, &format!("http://{addr}/opener"));
    evaluate(
        &opener,
        "void window.open('/hanging', '_blank', 'noopener')",
    );
    let popup = next_popup(&events);
    let popup_events = popup.events();
    thread::sleep(Duration::from_secs(1));
    popup.close(CloseOptions::default()).expect("close pop-up");
    let closes = std::iter::from_fn(|| popup_events.recv_timeout(PATIENCE))
        .any(|event| matches!(event, PageEvent::Closed));
    assert!(closes, "the pop-up never closed");
    assert_works(&opener, "after one that hung closes");
    browser.close().expect("close browser");
}
