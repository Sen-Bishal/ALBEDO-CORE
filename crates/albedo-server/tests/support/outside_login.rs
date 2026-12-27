//! An outside login service for tests: one signing key, its public half served
//! over HTTP, and tokens for whoever a test asks for.
#![allow(dead_code, reason = "each test file uses part of it")]

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use ring::rand::SystemRandom;
use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};
use serde_json::json;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

pub const ISSUER: &str = "https://login.example";

/// The cookie the test apps are told to read the token from.
pub const COOKIE: &str = "login_token";

struct Login {
    pair: EcdsaKeyPair,
    random: SystemRandom,
    keys_url: String,
}

/// The one service this test binary runs, started on first use.
fn login() -> &'static Login {
    static LOGIN: OnceLock<Login> = OnceLock::new();
    LOGIN.get_or_init(|| {
        let random = SystemRandom::new();
        let der =
            EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &random).expect("a key");
        let pair =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, der.as_ref(), &random)
                .expect("its pair");
        let point = pair.public_key().as_ref();
        let keys = json!({ "keys": [{
            "kty": "EC", "crv": "P-256", "kid": "k1", "alg": "ES256", "use": "sig",
            "x": URL_SAFE_NO_PAD.encode(&point[1..33]),
            "y": URL_SAFE_NO_PAD.encode(&point[33..65]),
        }]})
        .to_string();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("binds");
        let addr = listener.local_addr().expect("addr");
        // A thread, not a task: it outlives the runtime of whichever test
        // started it.
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut request = [0_u8; 4096];
                let _ = stream.read(&mut request);
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{keys}",
                    keys.len()
                );
            }
        });
        Login {
            pair,
            random,
            keys_url: format!("http://{addr}/keys"),
        }
    })
}

/// Give a scaffolded app this login: the `auth` block in its config and a
/// public `/sign-in` page for it to send people to.
pub fn add_to(app: &Path) {
    let config = app.join("albedo.config.ts");
    let source = std::fs::read_to_string(&config).expect("config");
    let declared = source.replacen(
        "export default {",
        &format!("export default {{\n  {}", auth_block()),
        1,
    );
    assert_ne!(source, declared, "the scaffold config changed shape");
    std::fs::write(config, declared).expect("config");
    std::fs::write(
        app.join("src/routes/sign-in.tsx"),
        "import { action } from \"albedo\";\n\
         export const ask_for_help = action(() => ({ ok: \"noted\" }));\n\
         export default function SignIn() { return <main>sign in elsewhere\
         <form action=\"action:ask_for_help\" method=\"POST\"><button>help</button></form>\
         </main>; }\n",
    )
    .expect("sign-in page");
}

/// Where the service publishes its keys.
pub fn keys_url() -> &'static str {
    &login().keys_url
}

/// The `auth` block of an app that signs people in with this service.
pub fn auth_block() -> String {
    format!(
        "auth: {{ login: \"/sign-in\", providers: {{ acme: {{ kind: \"delegated\", \
         jwks: \"{}\", issuer: \"{ISSUER}\", cookie: \"{COOKIE}\" }} }} }},",
        keys_url()
    )
}

/// A genuine token for `subject`, good for `lasts` seconds. A subject that is
/// an address is its own email.
pub fn token(subject: &str, lasts: i64) -> String {
    let login = login();
    let now = i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_secs(),
    )
    .expect("fits");
    let email = if subject.contains('@') {
        subject.to_string()
    } else {
        format!("{subject}@people.example")
    };
    let message = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(json!({ "alg": "ES256", "kid": "k1" }).to_string()),
        URL_SAFE_NO_PAD.encode(
            json!({
                "iss": ISSUER, "sub": subject, "exp": now + lasts,
                "email": email,
            })
            .to_string()
        )
    );
    let signature = login
        .pair
        .sign(&login.random, message.as_bytes())
        .expect("signs");
    format!("{message}.{}", URL_SAFE_NO_PAD.encode(signature.as_ref()))
}

/// The `Cookie` header of someone signed in as `subject`.
pub fn cookie(subject: &str) -> String {
    format!("{COOKIE}={}", token(subject, 3600))
}
