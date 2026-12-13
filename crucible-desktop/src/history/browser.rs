use crate::App;
use crate::history::Place;
use wasm_bindgen::{JsCast, JsValue, closure::Closure};

pub struct Browser {
    window: web_sys::Window,
    listener: Closure<dyn FnMut(web_sys::Event)>,
    session: String,
    address: String,
    stamp: Option<u32>,
    pub error: Option<String>,
}

impl Browser {
    fn install(handle: rune::AppHandle<App>) -> Option<Self> {
        let window = web_sys::window()?;
        let session = format!("{}-{}", js_sys::Date::now(), js_sys::Math::random());
        let event_session = session.clone();
        let listener = Closure::new(move |_: web_sys::Event| {
            let Some(window) = web_sys::window() else {
                return;
            };
            let Ok(address) = window.location().hash() else {
                return;
            };
            let state = window
                .history()
                .ok()
                .and_then(|history| history.state().ok())
                .and_then(|value| value.as_string());
            let stamped = state.is_some();
            let id = state.and_then(|value| {
                value
                    .strip_prefix(&format!("crucible:{event_session}:"))
                    .and_then(|id| id.parse::<u32>().ok())
            });
            handle.update(move |app, _| {
                if app
                    .browser_navigation
                    .as_ref()
                    .is_some_and(|browser| browser.address == address)
                {
                    return;
                }
                let Some(place) = Place::from_address(&address) else {
                    if let Some(browser) = &mut app.browser_navigation {
                        browser.error = Some("This address does not name a Crucible view.".into());
                    }
                    return;
                };
                app.restore_place(place.clone());
                if stamped {
                    app.history.seek(id, place.clone());
                } else {
                    app.history.saw(place.clone());
                }
                if let Some(browser) = &mut app.browser_navigation {
                    browser.write(&place, app.history.id(), true);
                }
            });
        });
        if window
            .add_event_listener_with_callback("popstate", listener.as_ref().unchecked_ref())
            .is_err()
        {
            return None;
        }
        if window
            .add_event_listener_with_callback("hashchange", listener.as_ref().unchecked_ref())
            .is_err()
        {
            let _ = window
                .remove_event_listener_with_callback("popstate", listener.as_ref().unchecked_ref());
            return None;
        }
        Some(Self {
            window,
            listener,
            session,
            address: String::new(),
            stamp: None,
            error: None,
        })
    }

    pub fn go(&mut self, direction: i32) {
        let result = self.window.history().and_then(|history| {
            if direction < 0 {
                history.back()
            } else {
                history.forward()
            }
        });
        if result.is_err() {
            self.error = Some("Could not navigate browser history.".into());
        }
    }

    pub fn write(&mut self, place: &Place, id: Option<u32>, replace: bool) {
        let address = place.address();
        if !replace && self.address == address {
            return;
        }
        let Some(id) = id else { return };
        let state = JsValue::from_str(&format!("crucible:{}:{id}", self.session));
        let result = self.window.history().and_then(|history| {
            if replace || self.stamp == Some(id) {
                history.replace_state_with_url(&state, "", Some(&address))
            } else {
                history.push_state_with_url(&state, "", Some(&address))
            }
        });
        if result.is_ok() {
            self.address = address;
            self.stamp = Some(id);
            self.error = None;
        } else {
            self.error = Some("Could not update this view’s browser address.".into());
        }
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        for event in ["popstate", "hashchange"] {
            let _ = self
                .window
                .remove_event_listener_with_callback(event, self.listener.as_ref().unchecked_ref());
        }
    }
}

pub fn mount(app: rune::App<App>) -> rune::App<App> {
    let handle = app.handle();
    let events = handle.clone();
    handle.update(move |state, _| {
        let Some(mut browser) = Browser::install(events) else {
            return;
        };
        let address = browser.window.location().hash().unwrap_or_default();
        if let Some(place) = Place::from_address(&address) {
            state.restore_place(place);
        } else if !address.is_empty() {
            browser.error = Some("This address does not name a Crucible view.".into());
        }
        let place = state.place();
        if browser.error.is_some() {
            browser.address = place.address();
        }
        state.history.saw(place.clone());
        if browser.error.is_none() {
            browser.write(&place, state.history.id(), true);
        }
        state.browser_navigation = Some(browser);
    });
    app.same_tab_router(move |href| {
        let Some(place) = Place::from_address(href) else {
            return false;
        };
        handle.update(move |state, tx| {
            state.restore_place(place);
            tx.motion(crate::ui::NAVIGATE);
        });
        true
    })
}
