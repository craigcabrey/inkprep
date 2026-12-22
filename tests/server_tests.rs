use std::io::Cursor;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::routing::get;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use http_body_util::BodyExt as _;
use image::{ImageFormat, Rgb, RgbImage};
use inkprep::auth::{AuthMode, AuthState, normalize_team_domain};
use inkprep::server::{AppState, build_app_router, build_health_router};
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use rsa::pkcs8::{EncodePrivateKey, LineEnding};
use rsa::traits::PublicKeyParts;
use rsa::{RsaPrivateKey, RsaPublicKey};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tower::ServiceExt as _;

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time after epoch")
        .as_secs()
}

fn synthetic_png(width: u32, height: u32) -> Vec<u8> {
    let mut img = RgbImage::new(width, height);
    for (x, y, px) in img.enumerate_pixels_mut() {
        let r = ((x * 255) / width.max(1)) as u8;
        let g = ((y * 255) / height.max(1)) as u8;
        let b = (((x + y) * 127) / (width + height).max(1)) as u8;
        *px = Rgb([r, g, b]);
    }
    let mut buf = Vec::new();
    img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
        .expect("encode synthetic PNG");
    buf
}

type MultipartField<'a> = (&'a str, Option<(&'a str, &'a str)>, Vec<u8>);

fn build_multipart(fields: Vec<MultipartField<'_>>) -> (String, Vec<u8>) {
    let boundary = "----inkprep-test-boundary-7f3c9";
    let mut body = Vec::new();
    for (name, file_meta, data) in fields {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        if let Some((filename, content_type)) = file_meta {
            body.extend_from_slice(
                format!(
                    "Content-Disposition: form-data; name=\"{name}\"; filename=\"{filename}\"\r\n\
                     Content-Type: {content_type}\r\n\r\n"
                )
                .as_bytes(),
            );
        } else {
            body.extend_from_slice(
                format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
            );
        }
        body.extend_from_slice(&data);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

async fn body_bytes(resp: axum::response::Response) -> Vec<u8> {
    resp.into_body()
        .collect()
        .await
        .expect("collect body")
        .to_bytes()
        .to_vec()
}

fn app_with_mode(mode: AuthMode) -> Router {
    let state = AppState::new(Arc::new(AuthState::new(mode)), 4);
    build_app_router(state)
}

struct TestJwtIssuer {
    encoding_key: EncodingKey,
    jwks_url: String,
    kid: String,
}

impl TestJwtIssuer {
    async fn start(kid: &str) -> Self {
        let mut rng = rand::thread_rng();
        let priv_key = RsaPrivateKey::new(&mut rng, 2048).expect("generate RSA-2048 key");
        let pub_key = RsaPublicKey::from(&priv_key);
        let pem = priv_key
            .to_pkcs8_pem(LineEnding::LF)
            .expect("encode private key PEM");
        let encoding_key =
            EncodingKey::from_rsa_pem(pem.as_bytes()).expect("build jsonwebtoken EncodingKey");

        let n = URL_SAFE_NO_PAD.encode(pub_key.n().to_bytes_be());
        let e = URL_SAFE_NO_PAD.encode(pub_key.e().to_bytes_be());
        let jwks = json!({
            "keys": [{
                "kid": kid,
                "kty": "RSA",
                "alg": "RS256",
                "use": "sig",
                "n": n,
                "e": e,
            }]
        });

        let jwks_router = Router::new().route(
            "/cdn-cgi/access/certs",
            get(move || {
                let doc = jwks.clone();
                async move { Json(doc) }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock JWKS listener");
        let addr = listener.local_addr().expect("mock JWKS local addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, jwks_router).await;
        });

        Self {
            encoding_key,
            jwks_url: format!("http://{addr}/cdn-cgi/access/certs"),
            kid: kid.to_owned(),
        }
    }

    fn sign<T: Serialize>(&self, kid: &str, claims: &T) -> String {
        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some(kid.to_owned());
        encode(&header, claims, &self.encoding_key).expect("sign JWT")
    }
}

#[derive(Serialize)]
struct ClaimsSingleAud<'a> {
    iss: &'a str,
    aud: &'a str,
    exp: u64,
    nbf: u64,
    email: &'a str,
}

#[derive(Serialize)]
struct ClaimsArrayAud<'a> {
    iss: &'a str,
    aud: Vec<&'a str>,
    exp: u64,
    email: &'a str,
}

#[test]
fn team_domain_normalization_strips_scheme_and_slash() {
    assert_eq!(
        normalize_team_domain("  HTTPS://MyTeam.cloudflareaccess.com///  "),
        Some("myteam.cloudflareaccess.com".to_owned())
    );
    assert_eq!(
        normalize_team_domain("http://example.cloudflareaccess.com/"),
        Some("example.cloudflareaccess.com".to_owned())
    );
    assert_eq!(normalize_team_domain(""), None);
    assert_eq!(normalize_team_domain("https://"), None);
    assert_eq!(
        normalize_team_domain("myteam.cloudflareaccess.com/extra/path"),
        None
    );
}

#[tokio::test]
async fn health_endpoints_return_ok() {
    let app = build_health_router();

    for path in ["/healthz", "/readyz"] {
        let resp = app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{path}");
        assert_eq!(body_bytes(resp).await, b"ok");
    }
}

#[tokio::test]
async fn unconfigured_auth_fails_closed_with_503() {
    let app = app_with_mode(AuthMode::Unconfigured);

    // JSON request to /
    let resp = app
        .clone()
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        resp.headers()
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    let json: Value = serde_json::from_slice(&body_bytes(resp).await).unwrap();
    assert!(
        json["error"]
            .as_str()
            .unwrap()
            .contains("CF_ACCESS_TEAM_DOMAIN")
    );

    // HTML browser request to /
    let resp_html = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/")
                .header(header::ACCEPT, "text/html,application/xhtml+xml")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_html.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        resp_html
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap()
            .contains("text/html")
    );

    // Static assets needed for the setup page should be allowed through with nosniff.
    for path in ["/style.css", "/favicon.svg"] {
        let resp_asset = app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp_asset.status(), StatusCode::OK, "{path}");
        assert_eq!(
            resp_asset
                .headers()
                .get(header::X_CONTENT_TYPE_OPTIONS)
                .and_then(|v| v.to_str().ok()),
            Some("nosniff"),
            "{path}"
        );
    }

    // API request
    let resp_api = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/process")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_api.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn enforced_auth_validates_cf_access_jwt_against_jwks() {
    let issuer = TestJwtIssuer::start("test-kid-1").await;
    let team_domain = "myteam.cloudflareaccess.com";
    let expected_iss = format!("https://{team_domain}");
    let expected_aud = "expected-aud-tag-12345";

    let app = app_with_mode(AuthMode::Enforced {
        team_domain: team_domain.to_owned(),
        aud: expected_aud.to_owned(),
        jwks_url: issuer.jwks_url.clone(),
    });

    // Missing header -> 403
    let resp = app
        .clone()
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Valid RS256 JWT -> 200 on /
    let now = now_secs();
    let valid_jwt = issuer.sign(
        &issuer.kid,
        &ClaimsSingleAud {
            iss: &expected_iss,
            aud: expected_aud,
            exp: now + 300,
            nbf: now.saturating_sub(10),
            email: "parent@example.com",
        },
    );
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/")
                .header("Cf-Access-Jwt-Assertion", &valid_jwt)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Valid RS256 JWT -> 200 on POST /api/process
    let png = synthetic_png(320, 240);
    let (ctype, body) = build_multipart(vec![("image", Some(("baby.png", "image/png")), png)]);
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/process")
                .header("Cf-Access-Jwt-Assertion", &valid_jwt)
                .header(header::CONTENT_TYPE, ctype)
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Array aud containing expected -> 200
    let array_aud_jwt = issuer.sign(
        &issuer.kid,
        &ClaimsArrayAud {
            iss: &expected_iss,
            aud: vec!["other-aud", expected_aud],
            exp: now + 300,
            email: "parent@example.com",
        },
    );
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/")
                .header("Cf-Access-Jwt-Assertion", &array_aud_jwt)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Expired JWT -> 403
    let expired_jwt = issuer.sign(
        &issuer.kid,
        &ClaimsSingleAud {
            iss: &expected_iss,
            aud: expected_aud,
            exp: now.saturating_sub(300),
            nbf: now.saturating_sub(600),
            email: "parent@example.com",
        },
    );
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/")
                .header("Cf-Access-Jwt-Assertion", &expired_jwt)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Wrong aud -> 403
    let wrong_aud_jwt = issuer.sign(
        &issuer.kid,
        &ClaimsSingleAud {
            iss: &expected_iss,
            aud: "wrong-aud",
            exp: now + 300,
            nbf: now.saturating_sub(10),
            email: "parent@example.com",
        },
    );
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/")
                .header("Cf-Access-Jwt-Assertion", &wrong_aud_jwt)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Wrong iss -> 403
    let wrong_iss_jwt = issuer.sign(
        &issuer.kid,
        &ClaimsSingleAud {
            iss: "https://attacker.cloudflareaccess.com",
            aud: expected_aud,
            exp: now + 300,
            nbf: now.saturating_sub(10),
            email: "parent@example.com",
        },
    );
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/")
                .header("Cf-Access-Jwt-Assertion", &wrong_iss_jwt)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Unknown kid -> 403
    let unknown_kid_jwt = issuer.sign(
        "unknown-kid-999",
        &ClaimsSingleAud {
            iss: &expected_iss,
            aud: expected_aud,
            exp: now + 300,
            nbf: now.saturating_sub(10),
            email: "parent@example.com",
        },
    );
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/")
                .header("Cf-Access-Jwt-Assertion", &unknown_kid_jwt)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn static_assets_and_security_headers() {
    let app = app_with_mode(AuthMode::Disabled);

    let cases = [
        ("/", "text/html"),
        ("/app.js", "text/javascript"),
        ("/style.css", "text/css"),
        ("/favicon.svg", "image/svg+xml"),
    ];

    for (path, expected_ctype) in cases {
        let resp = app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{path}");
        let ctype = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap();
        assert!(ctype.contains(expected_ctype), "{path}: got {ctype}");
        assert_eq!(
            resp.headers()
                .get(header::X_CONTENT_TYPE_OPTIONS)
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );
        assert_eq!(
            resp.headers()
                .get(header::REFERRER_POLICY)
                .and_then(|v| v.to_str().ok()),
            Some("no-referrer")
        );
        assert_eq!(
            resp.headers()
                .get(header::X_FRAME_OPTIONS)
                .and_then(|v| v.to_str().ok()),
            Some("DENY")
        );
        let csp = resp
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .and_then(|v| v.to_str().ok())
            .unwrap();
        assert!(csp.contains("default-src 'self'"));
        assert!(csp.contains("script-src 'self'"));
        assert!(csp.contains("style-src 'self'"));
    }
}

#[tokio::test]
async fn process_landscape_portrait_crop_and_preview() {
    let app = app_with_mode(AuthMode::Disabled);
    let png = synthetic_png(800, 600);

    // Default auto orientation on 800x600 -> 1600x1200 JPEG
    let (ctype, body) = build_multipart(vec![(
        "image",
        Some(("Baby Photo!!.png", "image/png")),
        png.clone(),
    )]);
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/process")
                .header(header::CONTENT_TYPE, ctype)
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("image/jpeg")
    );
    assert_eq!(
        resp.headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    assert_eq!(
        resp.headers()
            .get("x-inkprep-width")
            .and_then(|v| v.to_str().ok()),
        Some("1600")
    );
    assert_eq!(
        resp.headers()
            .get("x-inkprep-height")
            .and_then(|v| v.to_str().ok()),
        Some("1200")
    );
    let crop_hdr = resp
        .headers()
        .get("x-inkprep-crop")
        .and_then(|v| v.to_str().ok())
        .unwrap();
    assert_eq!(crop_hdr.split(',').count(), 4);
    let disp = resp
        .headers()
        .get(header::CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .unwrap();
    assert_eq!(disp, "inline; filename=\"Baby-Photo-aura.jpg\"");

    let jpeg_bytes = body_bytes(resp).await;
    let decoded = image::load_from_memory(&jpeg_bytes).expect("decode output JPEG");
    assert_eq!(decoded.width(), 1600);
    assert_eq!(decoded.height(), 1200);

    // Explicit portrait + comma-separated manual crop -> 1200x1600
    let (ctype, body) = build_multipart(vec![
        ("image", Some(("baby.png", "image/png")), png.clone()),
        ("orientation", None, b"portrait".to_vec()),
        ("crop", None, b"0.1,0.1,0.6,0.8".to_vec()),
    ]);
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/process")
                .header(header::CONTENT_TYPE, ctype)
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("x-inkprep-width")
            .and_then(|v| v.to_str().ok()),
        Some("1200")
    );
    assert_eq!(
        resp.headers()
            .get("x-inkprep-height")
            .and_then(|v| v.to_str().ok()),
        Some("1600")
    );
    let decoded = image::load_from_memory(&body_bytes(resp).await).expect("decode portrait JPEG");
    assert_eq!(decoded.width(), 1200);
    assert_eq!(decoded.height(), 1600);

    // JSON crop -> 200
    let (ctype, body) = build_multipart(vec![
        ("image", Some(("baby.png", "image/png")), png.clone()),
        (
            "crop",
            None,
            br#"{"x":0.1,"y":0.1,"w":0.6,"h":0.8}"#.to_vec(),
        ),
    ]);
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/process")
                .header(header::CONTENT_TYPE, ctype)
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Preview endpoint -> 200 image/jpeg with matching portrait dimensions
    let (ctype, body) = build_multipart(vec![
        ("image", Some(("baby.png", "image/png")), png),
        ("orientation", None, b"portrait".to_vec()),
        ("crop", None, b"0.1,0.1,0.6,0.8".to_vec()),
    ]);
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/preview")
                .header(header::CONTENT_TYPE, ctype)
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("image/jpeg")
    );
    assert_eq!(
        resp.headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let decoded = image::load_from_memory(&body_bytes(resp).await).expect("decode preview JPEG");
    assert_eq!(decoded.width(), 1200);
    assert_eq!(decoded.height(), 1600);
}

#[tokio::test]
async fn process_error_cases_return_clean_json() {
    let app = app_with_mode(AuthMode::Disabled);

    // Missing image field -> 400
    let (ctype, body) = build_multipart(vec![("orientation", None, b"landscape".to_vec())]);
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/process")
                .header(header::CONTENT_TYPE, ctype)
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let json: Value = serde_json::from_slice(&body_bytes(resp).await).unwrap();
    assert!(json["error"].is_string());

    // Corrupted image bytes -> 415
    let (ctype, body) = build_multipart(vec![(
        "image",
        Some(("broken.jpg", "image/jpeg")),
        b"not a real image at all".to_vec(),
    )]);
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/process")
                .header(header::CONTENT_TYPE, ctype)
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let json: Value = serde_json::from_slice(&body_bytes(resp).await).unwrap();
    assert!(json["error"].is_string());

    // Invalid orientation -> 400
    let (ctype, body) = build_multipart(vec![
        ("image", Some(("a.png", "image/png")), synthetic_png(64, 64)),
        ("orientation", None, b"upside-down".to_vec()),
    ]);
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/process")
                .header(header::CONTENT_TYPE, ctype)
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn original_endpoint_preserves_aspect_and_skips_enhancement() {
    let app = app_with_mode(AuthMode::Disabled);

    // Solid mid-muted color where Aura enhancement (tone curve + CLAHE + vibrance) would shift values.
    let src_rgb = [140u8, 105u8, 90u8];
    let mut small_img = RgbImage::new(400, 200);
    for px in small_img.pixels_mut() {
        *px = Rgb(src_rgb);
    }
    let mut small_png = Vec::new();
    small_img
        .write_to(&mut Cursor::new(&mut small_png), ImageFormat::Png)
        .expect("encode small solid PNG");

    // 400x200 stays 400x200, no content-disposition, no-store, RGB closely matches input.
    let (ctype, body) = build_multipart(vec![(
        "image",
        Some(("sample.heic", "image/heic")),
        small_png.clone(),
    )]);
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/original")
                .header(header::CONTENT_TYPE, ctype)
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("image/jpeg")
    );
    assert_eq!(
        resp.headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    assert_eq!(
        resp.headers()
            .get("x-inkprep-width")
            .and_then(|v| v.to_str().ok()),
        Some("400")
    );
    assert_eq!(
        resp.headers()
            .get("x-inkprep-height")
            .and_then(|v| v.to_str().ok()),
        Some("200")
    );
    assert!(resp.headers().get(header::CONTENT_DISPOSITION).is_none());

    let orig_bytes = body_bytes(resp).await;
    let decoded = image::load_from_memory(&orig_bytes)
        .expect("decode original JPEG")
        .to_rgb8();
    assert_eq!(decoded.dimensions(), (400, 200));
    let center = decoded.get_pixel(200, 100);
    for ch in 0..3 {
        let diff = (center[ch] as i32 - src_rgb[ch] as i32).abs();
        assert!(
            diff <= 3,
            "channel {ch} shifted too much in /api/original: got {}, expected {}",
            center[ch],
            src_rgb[ch]
        );
    }

    // 2400x1200 downscales to 1600x800 preserving 2:1 aspect ratio.
    let large_png = synthetic_png(2400, 1200);
    let (ctype, body) = build_multipart(vec![(
        "image",
        Some(("wide.tiff", "image/tiff")),
        large_png,
    )]);
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/original")
                .header(header::CONTENT_TYPE, ctype)
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("x-inkprep-width")
            .and_then(|v| v.to_str().ok()),
        Some("1600")
    );
    assert_eq!(
        resp.headers()
            .get("x-inkprep-height")
            .and_then(|v| v.to_str().ok()),
        Some("800")
    );
    let decoded = image::load_from_memory(&body_bytes(resp).await).expect("decode downscaled JPEG");
    assert_eq!(decoded.width(), 1600);
    assert_eq!(decoded.height(), 800);

    // 1200x2400 portrait downscales to 800x1600 preserving 1:2 aspect ratio.
    let tall_png = synthetic_png(1200, 2400);
    let (ctype, body) = build_multipart(vec![("image", Some(("tall.png", "image/png")), tall_png)]);
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/original")
                .header(header::CONTENT_TYPE, ctype)
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("x-inkprep-width")
            .and_then(|v| v.to_str().ok()),
        Some("800")
    );
    assert_eq!(
        resp.headers()
            .get("x-inkprep-height")
            .and_then(|v| v.to_str().ok()),
        Some("1600")
    );

    // Missing image field -> 400 JSON error.
    let (ctype, body) = build_multipart(vec![("note", None, b"no-image".to_vec())]);
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/original")
                .header(header::CONTENT_TYPE, ctype)
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let json: Value = serde_json::from_slice(&body_bytes(resp).await).unwrap();
    assert!(json["error"].is_string());
}
