//! Each pinned build gets only its own capabilities.
use super::{Element, InterfaceNode, interface_document};
use base64::{Engine, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256};
use wasm_bindgen::{JsValue, closure::Closure, prelude::wasm_bindgen};
use wasm_bindgen_futures::future_to_promise;

#[wasm_bindgen(module = "/src/moderator_host.js")]
extern "C" {
    #[wasm_bindgen(catch, js_name = attachModerator)]
    fn attach(
        frame: &Element,
        html: &str,
        guidelines: js_sys::Uint8Array,
        read: JsValue,
        current: JsValue,
        journal_enabled: bool,
        signing_digest: JsValue,
        publisher: bool,
        push: JsValue,
        search: bool,
        origin: &str,
    ) -> Result<(), JsValue>;
}

// A collection path requests verification, never authority. Both file identities
// come from the locally compiled release. Only these bytes enter the document.
const PINS: &str = include_str!("moderator-assets.json");
const PUBLISHER_PINS: &str = include_str!("publisher-assets.json");
const PAYMENT_PINS: &str = include_str!("publisher-signing-assets.json");
const PAYMENT_ROOT: Option<&str> = option_env!("WEEB3_PUBLISHER_SIGNING_ROOT");
const UPLOAD_PINS: &str = include_str!("publisher-upload-assets.json");
const UPLOAD_ROOT: Option<&str> =
    Some("9547c00bf9f1c84ddceed5635ff9f81f976e21fa4259e1380a0551c1bfe392ad");
const PUBLISHER_ROOT: Option<&str> =
    Some("363607cffadf972abd4ca6d1338989418e28a0a6bbfc06931de052ca33f4fbc2");
const PARTICIPATION_PINS: &str = include_str!("moderator-participation-assets.json");
const JOURNAL_PINS: &str = include_str!("moderator-journal-assets.json");
const SIGNING_PINS: &str = include_str!("moderator-signing-assets.json");
const SIGNING_ROOT: Option<&str> = option_env!("WEEB3_MODERATOR_SIGNING_ROOT");
const JOURNAL_ROOT: &str = "a626cd8de8d90a357b468fee2f343e99560c190a8b5a492dae928a997475793b";
const PARTICIPATION_ROOT: &str = "735918504ff70f3e16537c1928bc2a9358a37c409a59582f9ea6a95e6c7d6be6";
const APPROVED_ROOT: &str = "e6878de5930b657c3635637d720c6613af38dd531842e550bbf9090692175f03";
const OLD_ROOT: &str = "05aa9220d88f70b5e4e05d4c501477f77f96ef5d05311a5f7000f1c2b6881ffc";
type Load<T> = Result<T, &'static str>;

#[cfg(feature = "model-a-release")]
const ORIGIN: &str = "https://weeb-3-model-a.github.io";
#[cfg(not(feature = "model-a-release"))]
const ORIGIN: &str = "https://localhost:8080";

pub(super) fn protected_shell() -> bool {
    cfg!(feature = "model-a-release")
        || expected_origin()
        || web_sys::window()
            .and_then(|w| w.location().origin().ok())
            .as_deref()
            == Some("https://weeb-3-model-a.github.io")
}

fn expected_origin() -> bool {
    web_sys::window()
        .and_then(|w| w.location().origin().ok())
        .as_deref()
        == Some(ORIGIN)
}

type Assets = [(String, u64, String); 2];

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Release {
    origin: String,
    apps: std::collections::BTreeMap<String, AppPin>,
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct AppPin {
    root: String,
    assets: Assets,
}

// Only compile-time pins can grant capabilities. An unbound build is inert.
fn release() -> Option<Release> {
    let release: Release = serde_json::from_str(option_env!("WEEB3_MODEL_A_PINS")?).ok()?;
    if release.origin != ORIGIN || release.apps.len() != 3 {
        return None;
    }
    let mut roots = std::collections::BTreeSet::new();
    for role in ["moderator", "publisher", "search"] {
        let pin = release.apps.get(role)?;
        if pin.root.len() != 64
            || hex::decode(&pin.root).is_err()
            || !roots.insert(&pin.root)
            || pin.assets[0].0 != "index.html"
            || pin.assets[1].0 != "MODERATION_GUIDELINES.md"
            || pin.assets.iter().any(|(_, n, h)| {
                *n == 0 || *n > 8 * 1024 * 1024 || h.len() != 64 || hex::decode(h).is_err()
            })
        {
            return None;
        }
    }
    Some(release)
}

pub(super) fn matches_release(resource: &str) -> bool {
    crate::bzz_stream::parse_bzz_resource(resource).is_some_and(|r| {
        let root = hex::encode(r.reference);
        matches!(
            r.path.as_str(),
            "isolated-moderator" | "isolated-publisher" | "isolated-search"
        ) || release().is_some_and(|p| p.apps.values().any(|app| app.root == root))
            || [OLD_ROOT, APPROVED_ROOT, PARTICIPATION_ROOT, JOURNAL_ROOT].contains(&root.as_str())
            || PUBLISHER_ROOT == Some(root.as_str())
            || PAYMENT_ROOT == Some(root.as_str())
            || UPLOAD_ROOT == Some(root.as_str())
            || SIGNING_ROOT == Some(root.as_str())
    })
}

async fn asset(
    node: &InterfaceNode,
    root: &str,
    generation: u64,
    (path, size, hash): (String, u64, String),
) -> Load<Vec<u8>> {
    let current =
        || node.network_id() == 10 && crate::stream::result_view_request_is_current(generation);
    if !current() {
        return Err("This application requires Swarm testnet.");
    }
    let metadata = node
        .resolve_bzz(format!("{root}/{path}"))
        .await
        .ok_or("Could not resolve an application file on Swarm.")?;
    if !current() || metadata.size != size {
        return Err("Selection changed or a file has the wrong length.");
    }
    let (bytes, _) = node
        .acquire_resolved_range(metadata, 0, size - 1)
        .await
        .ok_or("Could not retrieve an application file from Swarm.")?;
    if !current() || bytes.len() as u64 != size || hex::encode(Sha256::digest(&bytes)) != hash {
        return Err("Selection changed or verification failed.");
    }
    Ok(bytes)
}

pub(super) async fn load(node: &InterfaceNode, resource: &str, generation: u64) -> Load<Element> {
    if !expected_origin() {
        return Err("This viewer origin is not approved.");
    }
    let parsed =
        crate::bzz_stream::parse_bzz_resource(resource).ok_or("Invalid application reference.")?;
    let root = hex::encode(&parsed.reference);
    let publisher = parsed.path == "isolated-publisher";
    let search = parsed.path == "isolated-search";
    let bound = if cfg!(feature = "model-a-release") || search {
        let mut pins = release().ok_or("Verified application references are not configured.")?;
        let role = parsed
            .path
            .strip_prefix("isolated-")
            .ok_or("Missing application role.")?;
        Some(
            pins.apps
                .remove(role)
                .filter(|app| app.root == root)
                .ok_or("This reference is not approved for the requested role.")?
                .assets,
        )
    } else {
        None
    };
    let uploads = publisher
        && (bound.is_some()
            || (UPLOAD_ROOT == Some(root.as_str())
                && PAYMENT_ROOT != Some(root.as_str())
                && PUBLISHER_ROOT != Some(root.as_str())));
    let payments = uploads
        || (publisher
            && PAYMENT_ROOT == Some(root.as_str())
            && PUBLISHER_ROOT != Some(root.as_str()));
    if bound.is_none()
        && publisher
        && (root.len() != 64
            || (!payments && PUBLISHER_ROOT != Some(root.as_str()))
            || SIGNING_ROOT == Some(root.as_str())
            || [OLD_ROOT, APPROVED_ROOT, PARTICIPATION_ROOT, JOURNAL_ROOT].contains(&root.as_str()))
    {
        return Err("Publisher release not approved for this viewer.");
    }
    let signing = if bound.is_some() {
        parsed.path == "isolated-moderator"
    } else {
        root.len() == 64
            && SIGNING_ROOT == Some(root.as_str())
            && ![JOURNAL_ROOT, PARTICIPATION_ROOT, APPROVED_ROOT, OLD_ROOT].contains(&root.as_str())
    };
    let journal = signing || (bound.is_none() && root == JOURNAL_ROOT);
    let integrated = search || publisher || root == PARTICIPATION_ROOT || journal;
    if bound.is_none()
        && !publisher
        && ((!integrated && root != APPROVED_ROOT)
            || parsed.path != "isolated-moderator"
            || UPLOAD_ROOT == Some(root.as_str())
            || PAYMENT_ROOT == Some(root.as_str())
            || PUBLISHER_ROOT == Some(root.as_str()))
    {
        return Err(
            "This release predates isolated sessions. Open the isolated Moderator collection.",
        );
    }
    let [page, rules]: Assets = if let Some(assets) = bound {
        assets
    } else {
        serde_json::from_str(if uploads {
            UPLOAD_PINS
        } else if payments {
            PAYMENT_PINS
        } else if publisher {
            PUBLISHER_PINS
        } else if signing {
            SIGNING_PINS
        } else if journal {
            JOURNAL_PINS
        } else if integrated {
            PARTICIPATION_PINS
        } else {
            PINS
        })
        .map_err(|_| "Invalid application pins.")?
    };
    super::render_text_result("Retrieving and verifying the application from Swarm…");
    let (html, guidelines) = futures::try_join!(
        asset(node, &root, generation, page),
        asset(node, &root, generation, rules)
    )?;
    let html = std::str::from_utf8(&html).map_err(|_| "Invalid application HTML.")?;
    // The participation build already binds the existing wallet controls.
    // Only the previous connection preview needs its original adapter.
    let legacy;
    let html = if integrated {
        html
    } else {
        legacy = connection_document(html)?;
        legacy.as_str()
    };
    let frame = interface_document()
        .create_element("iframe")
        .map_err(|_| "Frame unavailable.")?;
    for (name, value) in [
        (
            "sandbox",
            if search {
                "allow-scripts allow-popups allow-popups-to-escape-sandbox"
            } else {
                "allow-scripts allow-downloads"
            },
        ),
        ("referrerpolicy", "no-referrer"),
        (
            "title",
            if search {
                "Swarm Search"
            } else if publisher {
                "Swarm Publish"
            } else {
                "Swarm Review"
            },
        ),
        ("width", "100%"),
        ("height", "640"),
    ] {
        frame
            .set_attribute(name, value)
            .map_err(|_| "Could not configure isolated frame.")?;
    }
    let live = node.clone();
    let current = Closure::<dyn Fn() -> bool>::new(move || {
        live.network_id() == 10 && crate::stream::result_view_request_is_current(generation)
    });
    let source = node.clone();
    let read = Closure::<dyn Fn(String) -> js_sys::Promise>::new(move |reference: String| {
        let source = source.clone();
        future_to_promise(async move {
            if source.network_id() != 10
                || !crate::stream::result_view_request_is_current(generation)
            {
                return Err("CANCELLED".into());
            }
            Ok(source.review_resource(reference).await.into())
        })
    });
    let push = if uploads {
        let source = node.clone();
        Closure::<dyn Fn(String, js_sys::Uint8Array, js_sys::Uint8Array) -> js_sys::Promise>::new(
            move |address, data, stamp| {
                let source = source.clone();
                future_to_promise(async move {
                    if source.network_id() != 10
                        || !crate::stream::result_view_request_is_current(generation)
                    {
                        return Err("CANCELLED".into());
                    }
                    Ok(source
                        .push_publisher_chunk(address, data, stamp)
                        .await
                        .into())
                })
            },
        )
        .into_js_value()
    } else {
        JsValue::UNDEFINED
    };
    // This synchronous verifier is held by the trusted shell, never the frame.
    let digest = if signing || payments {
        Closure::<dyn Fn(String) -> String>::new(|input: String| {
            let bytes = match input.strip_prefix("0x") {
                Some(raw) => match hex::decode(raw) {
                    Ok(b) => b,
                    Err(_) => return String::new(),
                },
                None => input.into_bytes(),
            };
            format!("0x{}", hex::encode(crate::conventions::keccak256(&bytes)))
        })
        .into_js_value()
    } else {
        JsValue::UNDEFINED
    };
    attach(
        &frame,
        html,
        js_sys::Uint8Array::from(guidelines.as_slice()),
        read.into_js_value(),
        current.into_js_value(),
        journal,
        digest,
        publisher,
        push,
        search,
        ORIGIN,
    )
    .map_err(|_| "This application requires its approved viewer.")?;
    Ok(frame)
}

// The source document has already passed its complete release hash. Bind only
// the local connection adapter into that one module. Replace the old CSP digest
// instead of adding an executable origin or allowing arbitrary inline scripts.
fn connection_document(html: &str) -> Load<String> {
    let (prefix, rest) = html
        .split_once("<script type=\"module\">")
        .ok_or("Missing release module.")?;
    let (module, suffix) = rest
        .split_once("</script>")
        .ok_or("Missing module terminator.")?;
    let digest = |s: &str| format!("'sha256-{}'", STANDARD.encode(Sha256::digest(s.as_bytes())));
    let original = digest(module);
    let marker = "statusLine.textContent = 'Public case review and encrypted vote recovery only. Wallet access is disabled.';";
    if !prefix.contains(&original) || !module.contains(marker) {
        return Err("Moderator bootstrap does not match the approved release.");
    }
    let adapter = include_str!("moderator_connection.js").replace("\r\n", "\n");
    let script = format!(
        "{}\n{}",
        module.replacen(marker, "mountConnection();", 1).replace(
            "op === 'read' ? 125000 : 20000",
            "op === 'connectChiado' ? 120000 : op === 'read' ? 125000 : 20000"
        ),
        adapter
    );
    if script.to_ascii_lowercase().contains("</script") {
        return Err("Invalid connection module.");
    }
    let prefix = prefix.replacen(&original, &digest(&script), 1);
    Ok(format!(
        "{prefix}<script type=\"module\">{script}</script>{suffix}"
    ))
}
