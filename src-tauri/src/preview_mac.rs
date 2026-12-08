//! macOS: the browser behaviour wry leaves out of WKWebView's delegates.
//!
//! wry's navigation delegate implements no `didReceiveAuthenticationChallenge`,
//! and WebKit answers an unhandled challenge by rejecting it: company SSO
//! (Kerberos / NTLM), HTTP Basic logins, client certificates and untrusted TLS
//! all dropped the navigation in silence. It implements no
//! `didFailProvisionalNavigation` either, and WKWebView has no built-in error
//! page, so a first load that failed — say a localhost redirect to an SSO host
//! that refused us — left the pane blank white.
//!
//! The methods are added to wry's own delegate classes at runtime rather than
//! forking wry. WebKit reads which delegate methods exist when a delegate is set,
//! so [`install`] must run before the preview webview is built; webviews built
//! earlier (Reado's own windows) keep their old behaviour, which is what we want.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::CStr;
use std::ptr;
use std::sync::Once;

use block2::Block;
use core_foundation::base::TCFType;
use objc2::encode::{Encoding, RefEncode};
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Imp, Sel};
use objc2::{msg_send, sel, ClassType, MainThreadMarker};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSPopUpButton, NSSecureTextField, NSTextField, NSView,
};
use objc2_foundation::{
    NSError, NSInteger, NSPoint, NSRect, NSSize, NSString, NSURLAuthenticationChallenge,
    NSURLAuthenticationMethodClientCertificate, NSURLAuthenticationMethodNegotiate,
    NSURLAuthenticationMethodServerTrust, NSURLCredential, NSURLCredentialPersistence,
    NSURLErrorDomain, NSURLErrorFailingURLErrorKey, NSURL,
};
use security_framework::identity::SecIdentity;
use security_framework::item::{ItemClass, ItemSearchOptions, Limit, Reference, SearchResult};

// NSURLSessionAuthChallengeDisposition
const USE_CREDENTIAL: NSInteger = 0;
const DEFAULT_HANDLING: NSInteger = 1;

type Completion = Block<dyn Fn(NSInteger, *mut NSURLCredential)>;

/// `SecTrustRef` / `SecIdentityRef` as Objective-C sees them, so `msg_send!`
/// passes them with the encoding the methods declare.
#[repr(C)]
struct SecTrustObj([u8; 0]);
unsafe impl RefEncode for SecTrustObj {
    const ENCODING_REF: Encoding = Encoding::Pointer(&Encoding::Struct("__SecTrust", &[]));
}
#[repr(C)]
struct SecIdentityObj([u8; 0]);
unsafe impl RefEncode for SecIdentityObj {
    const ENCODING_REF: Encoding = Encoding::Pointer(&Encoding::Struct("__SecIdentity", &[]));
}

thread_local! {
    /// Hosts whose invalid certificate the user chose to accept. Session-only,
    /// like Chrome's "Proceed": the next launch asks again.
    static TRUSTED_ANYWAY: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
    /// Client certificate picked per host (`None` = the user declined to send one).
    static CHOSEN_IDENTITY: RefCell<HashMap<String, Option<SecIdentity>>> =
        RefCell::new(HashMap::new());
}

/// Add the missing methods to wry's delegate classes. Idempotent; call before
/// building a preview webview.
pub fn install() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| unsafe {
        add_method(
            "WryNavigationDelegate",
            sel!(webView:didReceiveAuthenticationChallenge:completionHandler:),
            std::mem::transmute::<
                unsafe extern "C-unwind" fn(
                    *mut AnyObject,
                    Sel,
                    *mut AnyObject,
                    *mut NSURLAuthenticationChallenge,
                    *mut Completion,
                ),
                Imp,
            >(did_receive_challenge),
            c"v@:@@@?",
        );
        add_method(
            "WryNavigationDelegate",
            sel!(webView:didFailProvisionalNavigation:withError:),
            std::mem::transmute::<
                unsafe extern "C-unwind" fn(
                    *mut AnyObject,
                    Sel,
                    *mut AnyObject,
                    *mut AnyObject,
                    *mut NSError,
                ),
                Imp,
            >(did_fail_provisional),
            c"v@:@@@",
        );
        // `window.close()` from a popup the page opened (an SSO login window
        // closing itself once it has handed the token back).
        add_method(
            "WryWebViewUIDelegate",
            sel!(webViewDidClose:),
            std::mem::transmute::<
                unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject),
                Imp,
            >(did_close),
            c"v@:@",
        );
    });
}

/// wry's classes are registered under a mangled name (objc2 prefixes the module
/// path and suffixes a version so two copies of wry can coexist), so look one
/// up by its Rust type name rather than spelling the mangled form.
fn wry_class(name: &str) -> Option<&'static AnyClass> {
    let path = format!("::{name}");
    AnyClass::classes().iter().copied().find(|c| {
        let full = c.name().to_string_lossy();
        full == name
            || full
                .find(&path)
                .is_some_and(|i| !full[i + path.len()..].starts_with(char::is_alphabetic))
    })
}

/// Let the page open windows from script without a fresh click. WebKit's
/// default drops `window.open` (and scripted `target=_blank`) unless a click
/// happened within about a second, far stricter than Chrome, which keeps the
/// activation alive for seconds across `await`s. SSO libraries open their login
/// popup after an async step, so under WebKit's rule the button did nothing.
pub fn allow_script_popups(wkwebview: *mut std::ffi::c_void) {
    let Some(webview) = (unsafe { (wkwebview as *const AnyObject).as_ref() }) else {
        return;
    };
    let config: Retained<AnyObject> = unsafe { msg_send![webview, configuration] };
    let prefs: Retained<AnyObject> = unsafe { msg_send![&*config, preferences] };
    let _: () = unsafe { msg_send![&*prefs, setJavaScriptCanOpenWindowsAutomatically: true] };
}

unsafe fn add_method(class: &str, sel: Sel, imp: Imp, types: &CStr) {
    let Some(cls) = wry_class(class) else {
        crate::log::warn(
            "preview",
            "wry delegate class not found; browser auth/error handling is off",
            serde_json::json!({ "class": class }),
        );
        return;
    };
    // Returns NO if the class already has the method (a newer wry that
    // implements it): theirs wins, which is fine.
    unsafe {
        objc2::ffi::class_addMethod(
            (cls as *const AnyClass).cast_mut(),
            sel,
            imp,
            types.as_ptr(),
        )
    };
}

unsafe extern "C-unwind" fn did_receive_challenge(
    _this: *mut AnyObject,
    _cmd: Sel,
    _webview: *mut AnyObject,
    challenge: *mut NSURLAuthenticationChallenge,
    completion: *mut Completion,
) {
    let (challenge, completion) = unsafe { (&*challenge, &*completion) };
    let (disposition, credential) = answer(challenge);
    let cred_ptr = credential
        .as_ref()
        .map_or(ptr::null_mut(), |c| Retained::as_ptr(c).cast_mut());
    completion.call((disposition, cred_ptr));
}

/// Decide a challenge the way a desktop browser does.
fn answer(
    challenge: &NSURLAuthenticationChallenge,
) -> (NSInteger, Option<Retained<NSURLCredential>>) {
    let space = challenge.protectionSpace();
    let method = space.authenticationMethod();
    let host = space.host().to_string();
    let failures = challenge.previousFailureCount();

    if &*method == unsafe { NSURLAuthenticationMethodServerTrust } {
        // WebKit evaluates the chain itself (system trust store, so a company
        // root CA is honoured). Only a host the user already accepted is
        // overridden; an invalid certificate otherwise fails the load and
        // `did_fail_provisional` asks.
        if TRUSTED_ANYWAY.with(|t| t.borrow().contains(&host)) {
            let trust: *const SecTrustObj = unsafe { msg_send![&*space, serverTrust] };
            if !trust.is_null() {
                let cred: Retained<NSURLCredential> =
                    unsafe { msg_send![NSURLCredential::class(), credentialForTrust: trust] };
                return (USE_CREDENTIAL, Some(cred));
            }
        }
        return (DEFAULT_HANDLING, None);
    }

    if &*method == unsafe { NSURLAuthenticationMethodClientCertificate } {
        return match client_identity(&host) {
            Some(identity) => {
                let id = identity.as_concrete_TypeRef() as *const SecIdentityObj;
                let none: *const AnyObject = ptr::null();
                let cred: Retained<NSURLCredential> = unsafe {
                    msg_send![
                        NSURLCredential::class(),
                        credentialWithIdentity: id,
                        certificates: none,
                        persistence: NSURLCredentialPersistence::ForSession
                    ]
                };
                (USE_CREDENTIAL, Some(cred))
            }
            None => (USE_CREDENTIAL, None),
        };
    }

    // Kerberos: let the system answer with the Mac's ticket — the company SSO
    // that Chrome does as "ambient" auth. Only if that failed, ask.
    if &*method == unsafe { NSURLAuthenticationMethodNegotiate } && failures == 0 {
        return (DEFAULT_HANDLING, None);
    }

    // Basic, Digest, NTLM, or a Negotiate that the ticket didn't satisfy.
    if failures == 0 {
        if let Some(proposed) = challenge.proposedCredential() {
            if proposed.hasPassword() {
                return (USE_CREDENTIAL, Some(proposed));
            }
        }
    }
    let realm = space.realm().map(|r| r.to_string());
    match ask_login(&host, realm.as_deref(), failures > 0) {
        Some((user, pass)) => {
            let cred = NSURLCredential::credentialWithUser_password_persistence(
                &NSString::from_str(&user),
                &NSString::from_str(&pass),
                NSURLCredentialPersistence::ForSession,
            );
            (USE_CREDENTIAL, Some(cred))
        }
        // Cancelled: carry on without a credential, so the server's own 401
        // page shows, as in Chrome.
        None => (USE_CREDENTIAL, None),
    }
}

fn mtm() -> MainThreadMarker {
    MainThreadMarker::new().expect("WebKit delegate callbacks run on the main thread")
}

/// Username + password sheet for an HTTP auth challenge.
fn ask_login(host: &str, realm: Option<&str>, retry: bool) -> Option<(String, String)> {
    let mtm = mtm();
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str(&format!("Sign in to {host}")));
    let mut info = match realm {
        Some(r) if !r.is_empty() => format!("The site says: “{r}”"),
        _ => String::from("This site requires a username and password."),
    };
    if retry {
        info.insert_str(0, "The username or password was not accepted.\n");
    }
    alert.setInformativeText(&NSString::from_str(&info));
    alert.addButtonWithTitle(&NSString::from_str("Sign In"));
    alert.addButtonWithTitle(&NSString::from_str("Cancel"));

    let frame = |y| NSRect::new(NSPoint::new(0.0, y), NSSize::new(260.0, 22.0));
    let box_ = NSView::initWithFrame(
        mtm.alloc(),
        NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(260.0, 52.0)),
    );
    let user = NSTextField::initWithFrame(mtm.alloc(), frame(30.0));
    user.setPlaceholderString(Some(&NSString::from_str("Username")));
    let pass = NSSecureTextField::initWithFrame(mtm.alloc(), frame(0.0));
    pass.setPlaceholderString(Some(&NSString::from_str("Password")));
    box_.addSubview(&user);
    box_.addSubview(&pass);
    alert.setAccessoryView(Some(&box_));
    alert.layout();
    alert.window().setInitialFirstResponder(Some(&user));

    if alert.runModal() != NSAlertFirstButtonReturn {
        return None;
    }
    Some((
        user.stringValue().to_string(),
        pass.stringValue().to_string(),
    ))
}

/// The keychain identity to present to `host`, asked once per host per session.
fn client_identity(host: &str) -> Option<SecIdentity> {
    if let Some(chosen) = CHOSEN_IDENTITY.with(|c| c.borrow().get(host).cloned()) {
        return chosen;
    }
    let identities: Vec<SecIdentity> = ItemSearchOptions::new()
        .class(ItemClass::identity())
        .load_refs(true)
        .limit(Limit::All)
        .search()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|r| match r {
            SearchResult::Ref(Reference::Identity(id)) => Some(id),
            _ => None,
        })
        .collect();
    // ponytail: lists every identity in the keychain rather than only those
    // issued by the CAs the server names (`distinguishedNames`); filter when
    // a long list of personal certificates makes the picker noisy.
    let chosen = if identities.is_empty() {
        None
    } else {
        pick_identity(host, &identities)
    };
    CHOSEN_IDENTITY.with(|c| c.borrow_mut().insert(host.to_string(), chosen.clone()));
    chosen
}

fn pick_identity(host: &str, identities: &[SecIdentity]) -> Option<SecIdentity> {
    let mtm = mtm();
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str(&format!(
        "{host} asks for a certificate"
    )));
    alert.setInformativeText(&NSString::from_str(
        "Choose the certificate that identifies you to this site.",
    ));
    alert.addButtonWithTitle(&NSString::from_str("Continue"));
    alert.addButtonWithTitle(&NSString::from_str("Don't Send"));
    let popup = NSPopUpButton::initWithFrame_pullsDown(
        mtm.alloc(),
        NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(320.0, 26.0)),
        false,
    );
    for id in identities {
        let name = id
            .certificate()
            .map(|c| c.subject_summary())
            .unwrap_or_else(|_| String::from("(unnamed certificate)"));
        popup.addItemWithTitle(&NSString::from_str(&name));
    }
    alert.setAccessoryView(Some(&popup));
    if alert.runModal() != NSAlertFirstButtonReturn {
        return None;
    }
    let i = popup.indexOfSelectedItem();
    usize::try_from(i)
        .ok()
        .and_then(|i| identities.get(i).cloned())
}

unsafe extern "C-unwind" fn did_fail_provisional(
    _this: *mut AnyObject,
    _cmd: Sel,
    webview: *mut AnyObject,
    _navigation: *mut AnyObject,
    error: *mut NSError,
) {
    let (webview, error) = unsafe { (&*webview, &*error) };
    let code = error.code();
    let url_domain = &*error.domain() == unsafe { NSURLErrorDomain };
    // A load replaced by another (a redirect, a new navigation, the user typing
    // a URL) or turned into a download is not a failure.
    if (url_domain && code == -999)
        || (error.domain().to_string() == "WebKitErrorDomain" && code == 102)
    {
        return;
    }
    let url = error
        .userInfo()
        .objectForKey(unsafe { NSURLErrorFailingURLErrorKey })
        .and_then(|v| v.downcast::<NSURL>().ok())
        .and_then(|u| u.absoluteString())
        .map(|s| s.to_string())
        .unwrap_or_default();
    let reason = error.localizedDescription().to_string();

    // -1201..=-1204: expired, untrusted, unknown root, not yet valid — the
    // certificate errors Chrome lets you click through.
    if url_domain && (-1204..=-1201).contains(&code) {
        if let Some(host) = tauri::Url::parse(&url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_string))
        {
            if trust_anyway(&host, &reason) {
                TRUSTED_ANYWAY.with(|t| t.borrow_mut().insert(host));
                if let Some(nsurl) = NSURL::URLWithString(&NSString::from_str(&url)) {
                    let req: Retained<AnyObject> =
                        unsafe { msg_send![objc2::class!(NSURLRequest), requestWithURL: &*nsurl] };
                    let _: *mut AnyObject = unsafe { msg_send![webview, loadRequest: &*req] };
                }
                return;
            }
        }
    }

    let html = error_page(&url, &reason, code);
    let base = NSURL::URLWithString(&NSString::from_str(&url));
    let _: *mut AnyObject = unsafe {
        msg_send![
            webview,
            loadHTMLString: &*NSString::from_str(&html),
            baseURL: base.as_deref()
        ]
    };
}

fn trust_anyway(host: &str, reason: &str) -> bool {
    let alert = NSAlert::new(mtm());
    alert.setMessageText(&NSString::from_str(&format!(
        "The certificate for {host} is not valid"
    )));
    alert.setInformativeText(&NSString::from_str(&format!(
        "{reason}\n\nSomeone could be impersonating the site. Continue only if you know this \
         server (a local or company host with its own certificate)."
    )));
    alert.addButtonWithTitle(&NSString::from_str("Go Back"));
    alert.addButtonWithTitle(&NSString::from_str("Visit Anyway"));
    // Second button: the safe choice is the default (Return).
    alert.runModal() == NSAlertFirstButtonReturn + 1
}

fn did_close_window(webview: &AnyObject) {
    let window: Option<Retained<AnyObject>> = unsafe { msg_send![webview, window] };
    if let Some(window) = window {
        // performClose, not close: it goes through Tauri's CloseRequested, which
        // tears the window down properly (and refuses it for the docked pane).
        let none: Option<&AnyObject> = None;
        let _: () = unsafe { msg_send![&*window, performClose: none] };
    }
}

unsafe extern "C-unwind" fn did_close(_this: *mut AnyObject, _cmd: Sel, webview: *mut AnyObject) {
    did_close_window(unsafe { &*webview });
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Shown in place of the blank page a failed load used to leave.
fn error_page(url: &str, reason: &str, code: NSInteger) -> String {
    format!(
        r#"<!doctype html><meta charset="utf-8"><title>Can't open page</title>
<style>
:root{{color-scheme:light dark}}
body{{font:14px/1.5 -apple-system,BlinkMacSystemFont,sans-serif;margin:0;display:grid;place-items:center;min-height:100vh;color:CanvasText;background:Canvas}}
main{{max-width:520px;padding:24px}}
h1{{font-size:20px;margin:0 0 8px}}
p{{margin:0 0 12px;opacity:.8}}
code{{word-break:break-all;font-size:12px}}
button{{font:inherit;padding:6px 14px;border-radius:6px}}
</style>
<main>
<h1>Can't open this page</h1>
<p>{reason}</p>
<p><code>{url}</code></p>
<p><small>Error {code}</small></p>
<button data-u="{url}" onclick="location.replace(this.dataset.u)">Try Again</button>
</main>"#,
        reason = esc(reason),
        url = esc(url),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_page_escapes_what_it_shows() {
        let page = error_page("http://x/?a=\"><script>", "bad <b>", -1003);
        assert!(!page.contains("<script>"));
        assert!(!page.contains("<b>"));
        assert!(page.contains("&quot;&gt;&lt;script&gt;"));
        assert!(page.contains("Error -1003"));
    }
}
