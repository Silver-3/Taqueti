#![allow(non_snake_case)]

use dioxus::prelude::*;
use wasm_bindgen::prelude::*;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = ["window", "__TAURI__", "core"])]
    async fn invoke(cmd: &str, args: JsValue) -> JsValue;
}

pub fn App() -> Element {
    let mut version = use_signal(String::new);

    use_effect(move || {
        wasm_bindgen_futures::spawn_local(async move {
            let reply = invoke("app_version", JsValue::NULL).await;
            version.set(reply.as_string().unwrap_or_default());
        });
    });

    rsx! {
        link { rel: "stylesheet", href: asset!("/assets/styles.css") }
        main {
            class: "shell",
            h1 { "Taqueti" }
            p { "A Matrix client inspired by Element, written in Rust." }
            p { class: "version", "{version}" }
        }
    }
}
