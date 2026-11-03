use rustwright::{chromium, ActionOptions, Browser, CloseOptions, ConnectOptions, GotoOptions};
use serde_json::Value;
use std::path::PathBuf;

const DEFAULT_ENDPOINT: &str = "ws://127.0.0.1:9333/devtools/browser";
const DEFAULT_URL: &str = "http://127.0.0.1:8765/form.html";
const RESUME: &str = "/Users/koritar/Documents/resume.pdf";

fn main() {
    if let Err(error) = run() {
        eprintln!("f1_probe failed: {error}");
        std::process::exit(1);
    }
}

fn run() -> rustwright::Result<()> {
    let mut args = std::env::args().skip(1);
    let endpoint = args.next().unwrap_or_else(|| DEFAULT_ENDPOINT.to_string());
    let url = args.next().unwrap_or_else(|| DEFAULT_URL.to_string());
    let browser = chromium().connect_over_cdp(ConnectOptions::new(endpoint))?;
    probe(&browser, &url)
}

fn probe(browser: &Browser, url: &str) -> rustwright::Result<()> {
    let page = browser.new_page()?;
    page.goto(url, GotoOptions::default())?;

    page.set_input_files("div.dropzone input[type=file]", &[PathBuf::from(RESUME)])?;
    let uploaded = page.evaluate(
        "() => { const input = document.querySelector('div.dropzone input[type=file]'); \
         return input && input.files[0] ? input.files[0].name : null; }",
        None,
        ActionOptions::default(),
    )?;
    println!("files[0]={uploaded}");
    if uploaded.as_str() != Some("resume.pdf") {
        return Err(failure("file input did not receive resume.pdf"));
    }

    let points = page.evaluate(
        "(() => { \
           const target = document.getElementById('f1-click-target'); \
           const box = document.getElementById('f1-scroll'); \
           if (!target || !box) return null; \
           window.__f1Click = null; \
           document.addEventListener('click', (event) => { \
             window.__f1Click = { id: event.target.id || null, x: event.clientX, y: event.clientY }; \
           }, true); \
           const targetRect = target.getBoundingClientRect(); \
           const boxRect = box.getBoundingClientRect(); \
           return { \
             click: { x: targetRect.left + targetRect.width / 2, y: targetRect.top + targetRect.height / 2 }, \
             wheel: { x: boxRect.left + boxRect.width / 2, y: boxRect.top + boxRect.height / 2 }, \
           }; \
         })()",
        None,
        ActionOptions::default(),
    )?;
    let click_x = coordinate(&points, "click", "x")?;
    let click_y = coordinate(&points, "click", "y")?;
    let wheel_x = coordinate(&points, "wheel", "x")?;
    let wheel_y = coordinate(&points, "wheel", "y")?;

    page.mouse_click(click_x, click_y, ActionOptions::default())?;
    let clicked = page.evaluate("() => window.__f1Click", None, ActionOptions::default())?;
    println!("clicked={clicked}");
    if clicked["id"].as_str() != Some("f1-click-target") {
        return Err(failure("coordinate click did not reach #f1-click-target"));
    }
    let clicked_x = clicked["x"].as_f64().unwrap_or(f64::NAN);
    let clicked_y = clicked["y"].as_f64().unwrap_or(f64::NAN);
    if (clicked_x - click_x).abs() > 1.0 || (clicked_y - click_y).abs() > 1.0 {
        return Err(failure("coordinate click landed at the wrong point"));
    }

    page.mouse_wheel(wheel_x, wheel_y, 240.0, ActionOptions::default())?;
    let mut scroll = Value::Null;
    for _ in 0..20 {
        scroll = page.evaluate(
            "() => ({ pageY: window.scrollY, boxY: document.getElementById('f1-scroll').scrollTop })",
            None,
            ActionOptions::default(),
        )?;
        if scroll["boxY"].as_f64().unwrap_or(0.0) > 0.0 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    println!("scroll={scroll}");
    if scroll["boxY"].as_f64().unwrap_or(0.0) <= 0.0 {
        return Err(failure("coordinate wheel did not scroll #f1-scroll"));
    }

    page.close(CloseOptions::default())
}

fn coordinate(value: &Value, area: &str, axis: &str) -> rustwright::Result<f64> {
    value[area][axis]
        .as_f64()
        .ok_or_else(|| failure(&format!("fixture has no {area}.{axis} coordinate")))
}

fn failure(message: &str) -> rustwright::Error {
    rustwright::Error::Message(message.to_string())
}
