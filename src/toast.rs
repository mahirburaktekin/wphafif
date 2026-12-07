//! Windows message toasts with a reply box and the sender's picture.
//! notify-rust's Windows toasts have no text input, so these are built
//! from toast XML directly.

use std::path::Path;
use std::sync::mpsc::{Receiver, channel};

use windows::Data::Xml::Dom::XmlDocument;
use windows::Foundation::{IPropertyValue, TypedEventHandler};
use windows::UI::Notifications::{
    ToastActivatedEventArgs, ToastDismissedEventArgs, ToastNotification, ToastNotificationManager,
};
use windows::core::{HSTRING, IInspectable, Interface};

/// Group all message toasts are put in, so one chat's can be replaced.
const GROUP: &str = "msgs";
/// Id of the reply box and the argument of its send button.
const INPUT: &str = "reply";

/// What the user did with a toast.
pub enum Response {
    Click,
    Reply(String),
    Closed,
}

/// A shown toast. Keep it until [`Shown::wait`] returns: dropping it
/// drops its event handlers.
pub struct Shown {
    _toast: ToastNotification,
    events: Receiver<Response>,
}

impl Shown {
    pub fn wait(self) -> Response {
        self.events.recv().unwrap_or(Response::Closed)
    }
}

/// Shows a toast for `tag` (one per chat): a new one replaces the toast
/// still shown for the same tag.
pub fn show(app_id: &str, tag: &str, title: &str, body: &str, image: Option<&Path>) -> windows::core::Result<Shown> {
    let doc = XmlDocument::new()?;
    doc.LoadXml(&HSTRING::from(xml(title, body, image)))?;
    let toast = ToastNotification::CreateToastNotification(&doc)?;
    toast.SetTag(&HSTRING::from(tag))?;
    toast.SetGroup(&HSTRING::from(GROUP))?;

    let (tx, events) = channel();
    let on_close = tx.clone();
    toast.Activated(&TypedEventHandler::<ToastNotification, IInspectable>::new(move |_, args| {
        let _ = tx.send(activated(args.as_ref()));
        Ok(())
    }))?;
    toast.Dismissed(&TypedEventHandler::<ToastNotification, ToastDismissedEventArgs>::new(move |_, _| {
        let _ = on_close.send(Response::Closed);
        Ok(())
    }))?;
    ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(app_id))?.Show(&toast)?;
    Ok(Shown { _toast: toast, events })
}

/// Takes the toast for `tag` out of the notification centre.
pub fn remove(app_id: &str, tag: &str) {
    if let Ok(history) = ToastNotificationManager::History() {
        let _ = history.RemoveGroupedTagWithId(&HSTRING::from(tag), &HSTRING::from(GROUP), &HSTRING::from(app_id));
    }
}

fn activated(args: Option<&IInspectable>) -> Response {
    let Some(args) = args.and_then(|a| a.cast::<ToastActivatedEventArgs>().ok()) else {
        return Response::Click;
    };
    if args.Arguments().is_ok_and(|a| a.to_string_lossy() == INPUT) {
        let text = args
            .UserInput()
            .and_then(|input| input.Lookup(&HSTRING::from(INPUT)))
            .and_then(|v| v.cast::<IPropertyValue>()?.GetString())
            .map(|s| s.to_string_lossy())
            .unwrap_or_default();
        return Response::Reply(text);
    }
    Response::Click
}

/// The toast's XML: title, text, the sender's round picture and a reply box.
fn xml(title: &str, body: &str, image: Option<&Path>) -> String {
    let image = image
        .map(|p| std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf()))
        .map(|p| format!(r#"<image placement="appLogoOverride" hint-crop="circle" src="{}"/>"#, esc(&p.to_string_lossy())))
        .unwrap_or_default();
    format!(
        r#"<toast launch="open"><visual><binding template="ToastGeneric"><text>{}</text><text>{}</text>{image}</binding></visual><actions><input id="{INPUT}" type="text" placeHolderContent="Yanıt yaz…"/><action content="Gönder" arguments="{INPUT}" hint-inputId="{INPUT}"/></actions></toast>"#,
        esc(title),
        esc(body),
    )
}

fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c if (c as u32) < 0x20 && c != '\n' && c != '\t' => {}
            c => out.push(c),
        }
    }
    out
}
