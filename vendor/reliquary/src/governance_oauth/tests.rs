//! The loopback provider uses a throwaway RSA test key. Its private half is fixture data.

use super::*;
use ring::rand::SystemRandom;
use ring::signature::{RSA_PKCS1_SHA256, RsaKeyPair};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::thread;

const AUDIENCE: &str = "reliquary-test-desktop";
const SUBJECT: &str = "shared-mercury-reliquary-subject";
const CODE: &str = "single-provider-code";

fn fixture_provider(listener: &TcpListener) -> CompanionOAuth {
    let base = format!("http://{}", listener.local_addr().unwrap());
    CompanionOAuth {
        client_id: AUDIENCE.to_owned(),
        client_secret: None,
        authorize: Url::parse(&format!("{base}/authorize")).unwrap(),
        token: Url::parse(&format!("{base}/token")).unwrap(),
        jwks: Url::parse(&format!("{base}/keys")).unwrap(),
        client: provider_client(false).unwrap(),
        pending: Mutex::new(HashMap::new()),
    }
}

fn test_fixture() -> Value {
    serde_json::from_str(include_str!("fixture.json")).unwrap()
}

fn signed_claims(
    mut claims: Value,
    invalid_claim: Option<(&str, Value)>,
    corrupt_signature: bool,
) -> String {
    if let Some((claim, invalid)) = invalid_claim {
        claims[claim] = invalid;
    }
    let fixture = test_fixture();
    let key = URL_SAFE_NO_PAD
        .decode(fixture["pkcs8"].as_str().unwrap())
        .unwrap();
    let pair = RsaKeyPair::from_pkcs8(&key).unwrap();
    let header = json!({"alg": "RS256", "kid": "fixture"});
    let signed = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header).unwrap()),
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap()),
    );
    let mut signature = vec![0; pair.public().modulus_len()];
    pair.sign(
        &RSA_PKCS1_SHA256,
        &SystemRandom::new(),
        signed.as_bytes(),
        &mut signature,
    )
    .unwrap();
    if corrupt_signature {
        signature[0] ^= 0x80;
    }
    format!("{signed}.{}", URL_SAFE_NO_PAD.encode(signature))
}

fn read_request(stream: &mut TcpStream) -> (String, String) {
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut input = BufReader::new(stream);
    let mut first = String::new();
    input.read_line(&mut first).unwrap();
    let mut length = 0;
    loop {
        let mut line = String::new();
        assert_ne!(input.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; length];
    input.read_exact(&mut body).unwrap();
    (first, String::from_utf8(body).unwrap())
}

fn send_json(mut request: TcpStream, value: &Value) {
    let body = serde_json::to_vec(value).unwrap();
    write!(
        request,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len(),
    ).unwrap();
    request.write_all(&body).unwrap();
}

fn serve_exchange(
    listener: TcpListener,
    authorize: Url,
    invalid_claim: Option<(&str, Value)>,
    corrupt_signature: bool,
) {
    let (mut stream, _) = listener.accept().unwrap();
    let (line, form) = read_request(&mut stream);
    assert_eq!(line, "POST /token HTTP/1.1\r\n");
    let form = Url::parse(&format!("http://localhost/?{form}")).unwrap();
    let query = loopback::query_field;
    assert_eq!(query(&form, "client_id").as_deref(), Some(AUDIENCE));
    assert_eq!(
        query(&form, "grant_type").as_deref(),
        Some("authorization_code")
    );
    assert_eq!(query(&form, "code").as_deref(), Some(CODE));
    assert_eq!(
        query(&form, "redirect_uri"),
        query(&authorize, "redirect_uri")
    );
    assert_eq!(query(&authorize, "client_id").as_deref(), Some(AUDIENCE));
    assert_eq!(query(&authorize, "scope").as_deref(), Some("openid"));
    assert_eq!(query(&authorize, "response_type").as_deref(), Some("code"));
    assert_eq!(
        query(&authorize, "code_challenge_method").as_deref(),
        Some("S256")
    );
    let verifier = query(&form, "code_verifier").unwrap();
    let digest = URL_SAFE_NO_PAD.encode(digest(&SHA256, verifier.as_bytes()));
    assert_eq!(
        query(&authorize, "code_challenge").as_deref(),
        Some(digest.as_str())
    );
    let now = unix_seconds().unwrap();
    let jwt = signed_claims(
        json!({
            "iss": ISSUER, "aud": AUDIENCE, "azp": AUDIENCE, "sub": SUBJECT,
            "iat": now, "exp": now + 60, "nonce": query(&authorize, "nonce").unwrap(),
        }),
        invalid_claim,
        corrupt_signature,
    );
    send_json(stream, &json!({"id_token": jwt}));
    let (mut stream, _) = listener.accept().unwrap();
    assert_eq!(read_request(&mut stream).0, "GET /keys HTTP/1.1\r\n");
    send_json(stream, &test_fixture()["jwks"]);
}

#[test]
fn loopback_exchange_checks_pkce_and_resolves_the_same_registered_phy() {
    use reliquary_governance::{
        MemberId, PhyOwnerId, PolicyCatalog, PolicyChange, PolicyMutation, ProfileConfig,
        ProfileId, RequestId,
    };

    let provider_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let provider = fixture_provider(&provider_listener);
    let browser = CompanionOAuthLoopback::bind().unwrap();
    let redirect = browser.redirect_uri();
    let start = provider.start(&redirect).unwrap();
    let authorize = Url::parse(&start.authorization_url).unwrap();
    let state = loopback::query_field(&authorize, "state").unwrap();
    let request = start.request.clone();
    let callback_thread = thread::spawn(move || browser.receive(&start).unwrap());

    let client = provider_client(false).unwrap();
    let rejected = client
        .get(&redirect)
        .query(&[("state", "unrelated"), ("code", CODE)])
        .send()
        .unwrap();
    assert_eq!(rejected.status(), 400);
    let accepted = client
        .get(&redirect)
        .query(&[("state", state.as_str()), ("code", CODE)])
        .send()
        .unwrap();
    assert_eq!(accepted.status(), 200);
    let callback = callback_thread.join().unwrap();

    let provider_thread =
        thread::spawn(move || serve_exchange(provider_listener, authorize, None, false));
    let actual = provider.complete(&request, callback).unwrap();
    provider_thread.join().unwrap();
    let hosted = VerifiedIdentity::from_verified_claims(ISSUER, SUBJECT);
    assert!(actual == hosted);

    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let profile = ProfileId::new();
    let catalog = PolicyCatalog::create(
        dir.path().join("policy.sqlite"),
        ProfileConfig {
            id: profile,
            owner: MemberId::new(),
            owner_identity: hosted.clone(),
            trusted_issuers: [ISSUER.to_owned()].into(),
            teams_enabled: true,
        },
    )
    .unwrap();
    let owner = catalog.resolve_identity(&hosted, None).unwrap();
    let phy = PhyOwnerId::from_bytes([4; 16]);
    catalog
        .apply(
            &owner,
            &PolicyMutation {
                request_id: RequestId::new(),
                expected_revision: catalog.snapshot(&owner).unwrap().revision,
                changes: vec![PolicyChange::RegisterPhy {
                    member: owner.member(),
                    owner: phy,
                }],
            },
        )
        .unwrap();
    let standalone = catalog.resolve_registered_identity(&actual).unwrap();
    let hosted = catalog.resolve_teams_registered_identity(&hosted).unwrap();
    assert_eq!(standalone.member(), hosted.member());
    assert_eq!(standalone.phy(), Some(phy));
    assert_eq!(standalone.phy(), hosted.phy());

    let replay = CompanionOAuthCallback {
        code: CODE.into(),
        state,
    };
    assert_eq!(
        provider.complete(&request, replay).err(),
        Some(CompanionOAuthError::Challenge)
    );
}

#[test]
fn invalid_signed_proof_is_rejected_and_consumes_its_challenge() {
    for (invalid_claim, corrupt_signature) in [
        (Some(("iss", json!("https://untrusted.test"))), false),
        (Some(("aud", json!("different-desktop"))), false),
        (Some(("azp", json!("different-party"))), false),
        (Some(("nonce", json!("other-request"))), false),
        (Some(("exp", json!(1))), false),
        (None, true),
    ] {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let provider = fixture_provider(&listener);
        let start = provider.start("http://127.0.0.1:12345/callback").unwrap();
        let authorize = Url::parse(&start.authorization_url).unwrap();
        let state = loopback::query_field(&authorize, "state").unwrap();
        let callback = || CompanionOAuthCallback {
            code: CODE.into(),
            state: state.clone(),
        };
        let wrong_state = CompanionOAuthCallback {
            code: CODE.into(),
            state: "wrong-state".into(),
        };
        assert_eq!(
            provider.complete(&start.request, wrong_state).err(),
            Some(CompanionOAuthError::Callback)
        );
        let provider_thread = thread::spawn(move || {
            serve_exchange(listener, authorize, invalid_claim, corrupt_signature)
        });
        assert_eq!(
            provider.complete(&start.request, callback()).err(),
            Some(CompanionOAuthError::Verification)
        );
        provider_thread.join().unwrap();
        assert_eq!(
            provider.complete(&start.request, callback()).err(),
            Some(CompanionOAuthError::Challenge)
        );
    }
}

#[test]
fn redirect_is_literal_loopback_and_expired_challenges_cannot_be_redeemed() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let provider = fixture_provider(&listener);
    for invalid in [
        "http://localhost:12345/callback",
        "http://127.1:12345/callback",
        "http://127.0.0.1/callback",
        "http://127.0.0.1:0/callback",
        "https://127.0.0.1:12345/callback",
        "http://127.0.0.1:12345/callback?q=1",
        "http://127.0.0.1:12345/callback#fragment",
        "http://user@127.0.0.1:12345/callback",
    ] {
        assert!(matches!(
            provider.start(invalid),
            Err(CompanionOAuthError::Redirect)
        ));
    }
    let start = provider.start("http://[::1]:12345/callback").unwrap();
    let authorize = Url::parse(&start.authorization_url).unwrap();
    let state = loopback::query_field(&authorize, "state").unwrap();
    provider
        .pending
        .lock()
        .unwrap()
        .get_mut(&start.request)
        .unwrap()
        .expires = Instant::now();
    let callback = CompanionOAuthCallback {
        code: CODE.into(),
        state,
    };
    assert_eq!(
        provider.complete(&start.request, callback).err(),
        Some(CompanionOAuthError::Challenge)
    );
}

#[test]
fn loopback_accepts_delayed_chunked_callback_on_accepted_socket() {
    let provider_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let provider = fixture_provider(&provider_listener);
    let browser = CompanionOAuthLoopback::bind().unwrap();
    let redirect = browser.redirect_uri();
    let start = provider.start(&redirect).unwrap();
    let authorize = Url::parse(&start.authorization_url).unwrap();
    let state = loopback::query_field(&authorize, "state").unwrap();
    let address = Url::parse(&redirect)
        .unwrap()
        .socket_addrs(|| None)
        .unwrap()[0];
    let callback_thread = thread::spawn(move || browser.receive(&start).unwrap());

    let mut client = std::net::TcpStream::connect(address).unwrap();
    // Pause after TCP connect so a non-blocking accepted socket would immediately hit WouldBlock.
    thread::sleep(Duration::from_millis(60));
    let part1 = format!("GET /callback?state={state}&");
    let part2 = format!("code={CODE} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n");
    client.write_all(part1.as_bytes()).unwrap();
    client.flush().unwrap();
    thread::sleep(Duration::from_millis(30));
    client.write_all(part2.as_bytes()).unwrap();
    client.flush().unwrap();

    let mut response = String::new();
    client.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
    let callback = callback_thread.join().unwrap();
    assert_eq!(callback.state, state);
    assert_eq!(callback.code, CODE);
}
