//! A page that never settles, which is where the driver's locks meet.

use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    sync::mpsc,
    thread,
    time::Duration,
};

use rustwright::{chromium, ActionOptions, GotoOptions, LaunchOptions};

// A page that keeps fetching, navigating within itself, logging, and adding,
// reloading and removing frames, and whose load never finishes.
const BUSY_PAGE: &str = r##"<!doctype html>
<button id="button" onclick="globalThis.clicks = (globalThis.clicks || 0) + 1">Button</button>
<input id="input">
<div id="text">text</div>
<iframe id="frame" src="/frame"></iframe>
<script>
  let tick = 0;
  setInterval(() => {
    tick += 1;
    fetch('/fetch?' + tick).catch(() => {});
    if (tick % 3 === 0) history.replaceState(null, '', '#' + tick);
    if (tick % 10 === 0) document.querySelector('#frame').src = '/frame?' + tick;
    if (tick % 37 === 0) {
      const frame = document.createElement('iframe');
      frame.src = '/frame?extra=' + tick;
      document.body.append(frame);
      setTimeout(() => frame.remove(), 30);
    }
    console.log('tick', tick);
  }, 4);
  new Image().src = '/never';
</script>"##;

fn serve(mut stream: TcpStream) {
    let mut bytes = [0_u8; 4096];
    let read = stream.read(&mut bytes).unwrap_or(0);
    let request = String::from_utf8_lossy(&bytes[..read]);
    let body = match request.split_whitespace().nth(1).unwrap_or("/") {
        "/" => BUSY_PAGE,
        "/never" => {
            // Until the browser hangs up.
            let _ = stream.read(&mut bytes);
            return;
        }
        _ => "<!doctype html><b>frame</b><script>location.hash = 'x'</script>",
    };
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

fn start_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let addr = listener.local_addr().expect("fixture server address");
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            thread::spawn(move || serve(stream));
        }
    });
    addr
}

#[test]
fn actions_on_a_page_that_never_settles_do_not_hang() {
    const ACTIONS: usize = 400;
    if chromium().executable_path().is_none() {
        eprintln!("skipping busy page test: Chromium executable unavailable");
        return;
    }
    // One taken out of order fails here, whether or not two threads meet over it.
    std::env::set_var("RUSTWRIGHT_CHECK_LOCK_ORDER", "1");
    let addr = start_server();
    let (action_tx, action_rx) = mpsc::channel();
    // On a thread of its own: an action that hangs takes its caller with it.
    let actions = thread::spawn(move || {
        let browser = chromium()
            .launch(LaunchOptions::default())
            .expect("launch browser");
        let page = browser.new_page().expect("new page");
        page.goto(
            &format!("http://{addr}/"),
            GotoOptions::default().wait_until("domcontentloaded"),
        )
        .expect("open busy page");
        let options = || ActionOptions::timeout(5_000.0);
        for action in 0..ACTIONS {
            let result = match action % 4 {
                0 => page.click("#button", options()),
                1 => page.fill("#input", &format!("value {action}"), options()),
                2 => page.type_text_with_options("#input", "a", None, options()),
                _ => page.inner_text("#text").map(drop),
            };
            // One that fails has at least answered.
            if let Err(error) = result {
                eprintln!("action {action}: {error}");
            }
            action_tx.send(()).expect("report action");
        }
        browser.close().expect("close browser");
    });
    for action in 0..ACTIONS {
        action_rx
            .recv_timeout(Duration::from_secs(30))
            .unwrap_or_else(|_| panic!("action {action} hung"));
    }
    actions.join().expect("every action returned");
}
