//! The image lightbox: a full-screen viewer for the timeline's image
//! messages. Opens on an image click, navigates the `m.image` events of
//! the room it was opened from, and pans, zooms, and rotates the current
//! one. The full file is downloaded through the same queue as the
//! timeline tiles — by event ID, so encrypted sources never reach the UI.

use std::rc::Rc;

use dioxus::html::geometry::WheelDelta;
use dioxus::prelude::*;

use crate::ipc::{self, DisplayContent, DisplayEvent, MediaState};
use crate::store::{AppData, Lightbox};
use crate::views::sidebar::initials;
use crate::views::timeline::{placeholder, progress_label, tile_sizing};

/// Wheel zoom coefficient: the scroll delta's share of the zoom factor.
const WHEEL_COEFF: f64 = 0.0025;
/// A press counts as a click — toggling the zoom — below this movement.
const CLICK_SLOP_PX: f64 = 10.0;
/// Zoom bounds, as a multiple of the fit-to-screen size.
const MIN_ZOOM: f64 = 0.2;
const MAX_ZOOM: f64 = 8.0;
/// What a clean click on the image jumps the zoom to.
const TOGGLE_ZOOM: f64 = 2.0;
/// Button zoom step, multiplicative.
const BUTTON_ZOOM_STEP: f64 = 1.25;

/// The image's view transform: zoom around the centre, pan in screen
/// pixels, rotation in degrees.
#[derive(Clone, Copy, PartialEq)]
struct View {
    zoom: f64,
    pan_x: f64,
    pan_y: f64,
    rotation: f64,
}

impl Default for View {
    fn default() -> Self {
        Self {
            zoom: 1.0,
            pan_x: 0.0,
            pan_y: 0.0,
            rotation: 0.0,
        }
    }
}

/// A press that may turn into a pan drag: where it started and the pan
/// to build on.
#[derive(Clone, Copy)]
struct Drag {
    start_x: f64,
    start_y: f64,
    start_pan_x: f64,
    start_pan_y: f64,
}

/// The viewport size, for anchoring a zoom to the cursor. The stage is a
/// full-screen overlay, so its centre is the viewport's centre.
fn viewport_size() -> (f64, f64) {
    let window = web_sys::window();
    let read =
        |getter: fn(&web_sys::Window) -> Result<wasm_bindgen::JsValue, wasm_bindgen::JsValue>| {
            window
                .as_ref()
                .and_then(|w| getter(w).ok())
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0)
        };
    (
        read(web_sys::Window::inner_width),
        read(web_sys::Window::inner_height),
    )
}

/// A pointer event's position in viewport coordinates, the frame every
/// drag and zoom anchor shares regardless of which element it landed on.
fn client_coords(evt: &Event<MouseData>) -> (f64, f64) {
    let point = evt.data.client_coordinates();
    (point.x, point.y)
}

/// The wheel's vertical scroll in pixels, whatever unit the device sent.
fn wheel_dy(evt: &Event<WheelData>) -> f64 {
    match evt.data.delta() {
        WheelDelta::Pixels(v) => v.y,
        WheelDelta::Lines(v) => v.y * 16.0,
        WheelDelta::Pages(v) => v.y * 100.0,
    }
}

/// Zoom to `new_zoom` keeping the point `(cx, cy)` — viewport
/// coordinates — fixed: the pan that keeps the image point under the
/// cursor in place as the scale changes around the stage centre.
fn zoom_at(mut view: Signal<View>, new_zoom: f64, cx: f64, cy: f64) {
    let current = *view.read();
    let new_zoom = new_zoom.clamp(MIN_ZOOM, MAX_ZOOM);
    if (new_zoom - current.zoom).abs() < f64::EPSILON {
        return;
    }
    let (vw, vh) = viewport_size();
    let dcx = cx - vw / 2.0;
    let dcy = cy - vh / 2.0;
    let ratio = new_zoom / current.zoom;
    view.set(View {
        zoom: new_zoom,
        pan_x: dcx * (1.0 - ratio) + ratio * current.pan_x,
        pan_y: dcy * (1.0 - ratio) + ratio * current.pan_y,
        rotation: current.rotation,
    });
}

/// Move to the neighbour image `delta` positions away, resetting the view
/// so each image opens fit-to-screen.
fn step(mut index: Signal<usize>, mut view: Signal<View>, len: usize, delta: isize) {
    if len == 0 {
        return;
    }
    let current = *index.read() as isize;
    let next = (current + delta).clamp(0, len as isize - 1);
    if next != current {
        index.set(next as usize);
        view.set(View::default());
    }
}

/// Keep the stage focused so its key handler stays live.
fn focus_stage() {
    use wasm_bindgen::JsCast;
    let Some(element) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id("lightbox-stage"))
    else {
        return;
    };
    if let Some(html) = element.dyn_ref::<web_sys::HtmlElement>() {
        let _ = html.focus();
    }
}

/// The event's timestamp as a readable date and local time.
fn format_datetime(ts_ms: u64) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let date = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(ts_ms as f64));
    format!(
        "{} {:02}, {} {:02}:{:02}",
        MONTHS[(date.get_month() as usize).min(11)],
        date.get_date(),
        date.get_full_year(),
        date.get_hours(),
        date.get_minutes()
    )
}

/// Save the current image through the shell's native save dialog.
fn spawn_download(event: &DisplayEvent) {
    let event_id = event.event_id.clone();
    wasm_bindgen_futures::spawn_local(async move {
        if let Err(message) = ipc::download_media(&event_id).await {
            tracing::warn!(%message, "lightbox media save failed");
        }
    });
}

#[component]
pub fn LightboxView(lightbox: Lightbox) -> Element {
    let data = use_context::<AppData>();
    // The signals the viewer touches, pulled out as `Copy` handles so the
    // handlers below can each capture one without sharing a binding.
    let mut lightbox_signal = data.lightbox;
    let mut media_full = data.media_full;

    let events = Rc::new(lightbox.events);
    let count = events.len();
    let index = use_signal(|| lightbox.index.min(count.saturating_sub(1)));
    let mut view = use_signal(View::default);
    let mut drag = use_signal(|| None::<Drag>);

    // The current image's full file: asked for by event ID (the shell
    // resolves encrypted sources), tracked beside the timeline's copy.
    let effect_events = Rc::clone(&events);
    use_effect(move || {
        let Some(event) = effect_events.get(*index.read()) else {
            return;
        };
        let event_id = event.event_id.clone();
        wasm_bindgen_futures::spawn_local(async move {
            let (mxc, state) = match ipc::request_media(&event_id, true).await {
                Ok(requested) => (Some(requested.mxc), requested.state),
                Err(message) => {
                    tracing::warn!(%message, "lightbox media request failed");
                    (None, MediaState::Failed { error: message })
                }
            };
            let mut entries = media_full.write();
            let entry = entries.entry(event_id).or_default();
            if let Some(mxc) = mxc {
                entry.mxc = Some(mxc);
            }
            entry.state = Some(state);
        });
    });

    // Keep the stage focused so its key handler stays live.
    use_effect(move || {
        focus_stage();
    });

    let Some(event) = events.get(*index.read()).cloned() else {
        return rsx! {};
    };
    let event_id = event.event_id.clone();
    let state = media_full
        .read()
        .get(&event_id)
        .and_then(|entry| entry.state.clone());
    let is_ready = matches!(state, Some(MediaState::Ready { .. }));

    let (media, body) = match &event.content {
        Some(DisplayContent::Message { media, body, .. }) => (media.clone(), body.clone()),
        _ => (None, String::new()),
    };
    let filename = media
        .as_ref()
        .and_then(|m| m.filename.clone())
        .unwrap_or(body);

    let placeholder_el: Element = match &media {
        Some(media) => placeholder(media),
        None => rsx! { div { class: "blurhash-fallback" } },
    };

    // The loading box borrows the tile's proportions so the blur doesn't
    // jump when the full image swaps in.
    let sizing = media.as_ref().map(tile_sizing).unwrap_or_default();

    let v = *view.read();
    let transform = format!(
        "translate({}px, {}px) scale({}) rotate({}deg)",
        v.pan_x, v.pan_y, v.zoom, v.rotation
    );

    let on_keydown = {
        let key_events = Rc::clone(&events);
        move |evt: Event<KeyboardData>| {
            let modifiers = evt.data.modifiers();
            let wants_download =
                modifiers.contains(Modifiers::CONTROL) || modifiers.contains(Modifiers::META);
            if evt.data.code() == Code::KeyS && wants_download {
                evt.prevent_default();
                if let Some(event) = key_events.get(*index.read()) {
                    let ready = media_full
                        .read()
                        .get(&event.event_id)
                        .is_some_and(|entry| matches!(entry.state, Some(MediaState::Ready { .. })));
                    if ready {
                        spawn_download(event);
                    }
                }
                return;
            }
            match evt.data.key() {
                Key::Escape => lightbox_signal.set(None),
                Key::ArrowLeft => step(index, view, count, -1),
                Key::ArrowRight => step(index, view, count, 1),
                _ => {}
            }
        }
    };

    rsx! {
        div {
            class: "lightbox",
            id: "lightbox-stage",
            tabindex: "0",
            onmousemove: move |evt: Event<MouseData>| {
                let Some(current) = *drag.read() else {
                    return;
                };
                let (cx, cy) = client_coords(&evt);
                let mut next = *view.read();
                next.pan_x = current.start_pan_x + (cx - current.start_x);
                next.pan_y = current.start_pan_y + (cy - current.start_y);
                view.set(next);
            },
            onmouseup: move |evt: Event<MouseData>| {
                let Some(current) = *drag.read() else {
                    return;
                };
                drag.set(None);
                let (cx, cy) = client_coords(&evt);
                let moved =
                    ((cx - current.start_x).powi(2) + (cy - current.start_y).powi(2)).sqrt();
                if moved < CLICK_SLOP_PX {
                    // A clean press toggles the zoom, anchored to the cursor.
                    if view.read().zoom - 1.0 < 0.01 {
                        zoom_at(view, TOGGLE_ZOOM, cx, cy);
                    } else {
                        view.set(View::default());
                    }
                }
            },
            onwheel: move |evt: Event<WheelData>| {
                evt.prevent_default();
                let dy = wheel_dy(&evt);
                if dy == 0.0 {
                    return;
                }
                let point = evt.data.client_coordinates();
                let factor = 1.0 - dy * WHEEL_COEFF;
                zoom_at(view, view.read().zoom * factor, point.x, point.y);
            },
            onkeydown: on_keydown,

            div {
                class: "lightbox-backdrop",
                onclick: move |_| lightbox_signal.set(None),
            }

            div {
                class: "lightbox-top",
                div {
                    class: "lightbox-sender",
                    div { class: "avatar", "{initials(&event.sender_name)}" }
                    div {
                        class: "lightbox-sender-text",
                        span { class: "lightbox-sender-name", "{event.sender_name}" }
                        span { class: "lightbox-time", "{format_datetime(event.ts)}" }
                    }
                }
                div { class: "lightbox-filename", "{filename}" }
                div {
                    class: "lightbox-toolbar",
                    button {
                        class: "lightbox-tool",
                        title: "Zoom out",
                        onclick: move |_| {
                            let (vw, vh) = viewport_size();
                            let target = view.read().zoom / BUTTON_ZOOM_STEP;
                            zoom_at(view, target, vw / 2.0, vh / 2.0);
                        },
                        "−"
                    }
                    button {
                        class: "lightbox-tool",
                        title: "Zoom in",
                        onclick: move |_| {
                            let (vw, vh) = viewport_size();
                            let target = view.read().zoom * BUTTON_ZOOM_STEP;
                            zoom_at(view, target, vw / 2.0, vh / 2.0);
                        },
                        "+"
                    }
                    button {
                        class: "lightbox-tool",
                        title: "Rotate left",
                        onclick: move |_| {
                            let mut next = *view.read();
                            next.rotation -= 90.0;
                            view.set(next);
                        },
                        "⟲"
                    }
                    button {
                        class: "lightbox-tool",
                        title: "Rotate right",
                        onclick: move |_| {
                            let mut next = *view.read();
                            next.rotation += 90.0;
                            view.set(next);
                        },
                        "⟳"
                    }
                    button {
                        class: "lightbox-tool",
                        title: "Download",
                        disabled: !is_ready,
                        onclick: {
                            let dl_events = Rc::clone(&events);
                            move |_| {
                                if let Some(event) = dl_events.get(*index.read()) {
                                    spawn_download(event);
                                }
                            }
                        },
                        "⬇"
                    }
                    button {
                        class: "lightbox-tool",
                        title: "Close",
                        onclick: move |_| lightbox_signal.set(None),
                        "✕"
                    }
                }
            }

            div {
                class: "lightbox-image-wrap",
                style: "{transform}",
                onmousedown: move |evt: Event<MouseData>| {
                    evt.prevent_default();
                    focus_stage();
                    let (cx, cy) = client_coords(&evt);
                    let current = *view.read();
                    drag.set(Some(Drag {
                        start_x: cx,
                        start_y: cy,
                        start_pan_x: current.pan_x,
                        start_pan_y: current.pan_y,
                    }));
                },
                match state {
                    Some(MediaState::Ready { path }) => rsx! {
                        img {
                            class: "lightbox-image",
                            src: "{ipc::asset_url(&path)}",
                            alt: "{filename}",
                            draggable: "false",
                        }
                    },
                    Some(MediaState::Failed { error }) => rsx! {
                        div {
                            class: "lightbox-media-error",
                            span { "Couldn't load the image: {error}" }
                            button {
                                class: "retry-button",
                                title: "Retry the download",
                                onmousedown: move |evt: Event<MouseData>| {
                                    // Keep the press off the pan-drag handler.
                                    evt.stop_propagation();
                                },
                                onclick: move |_| {
                                    let event_id = event_id.clone();
                                    wasm_bindgen_futures::spawn_local(async move {
                                        if let Ok(requested) =
                                            ipc::request_media(&event_id, true).await
                                        {
                                            let mut entries = media_full.write();
                                            if let Some(entry) = entries.get_mut(&event_id) {
                                                entry.mxc = Some(requested.mxc);
                                                entry.state = Some(requested.state);
                                            }
                                        }
                                    });
                                },
                                "Retry"
                            }
                        }
                    },
                    Some(MediaState::Downloading { received, total }) => rsx! {
                        div {
                            class: "lightbox-loading",
                            style: "{sizing}",
                            {placeholder_el}
                            span { class: "media-progress", "{progress_label(received, total)}" }
                        }
                    },
                    None => rsx! {
                        div {
                            class: "lightbox-loading",
                            style: "{sizing}",
                            {placeholder_el}
                        }
                    },
                }
            }

            button {
                class: "lightbox-nav prev",
                title: "Previous image",
                disabled: *index.read() == 0,
                onclick: move |_| step(index, view, count, -1),
                "‹"
            }
            button {
                class: "lightbox-nav next",
                title: "Next image",
                disabled: *index.read() + 1 >= count,
                onclick: move |_| step(index, view, count, 1),
                "›"
            }
        }
    }
}
