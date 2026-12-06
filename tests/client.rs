//! `PaymentsClient` against a one-shot local HTTP server: every request is
//! signed as the router verifies it (the server checks it with the same
//! function the router uses), the `data` of the answer is parsed, and an
//! error answer keeps the router's `error_code` and `details`.

use std::time::Duration;

use chrono::Utc;
use payments_sdk::PaymentsError;
use payments_sdk::client::{
    PaymentsClient, PaymentsConfig, PaymentsGateway, ProviderSubscriptions,
};
use payments_sdk::model::{
    AdoptProviderSubscription, CreateIntent, CreateSubscription, ExtraChargeStatus, IntentStatus,
    PriceTier, Proration, ProviderSubscriptionStatus, UsageEvent,
};
use payments_sdk::signature::{build_message, verify, within_window};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use uuid::Uuid;

const SLUG: &str = "turnosqr-dev";
const SECRET: &str = "test-merchant-secret-0123456789";

/// What the server saw: method, path, headers (lower-cased names) and body.
struct Seen {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Seen {
    fn header(&self, name: &str) -> String {
        self.headers
            .iter()
            .find(|(key, _)| key == &name.to_lowercase())
            .map(|(_, value)| value.clone())
            .unwrap_or_default()
    }

    /// Whether the request is signed as the router checks it.
    fn is_signed(&self) -> bool {
        let timestamp = self.header("X-Payments-Timestamp");
        let fresh = timestamp
            .parse::<i64>()
            .is_ok_and(|ts| within_window(ts, Utc::now().timestamp()));
        let message = build_message(
            &timestamp,
            &self.header("X-Payments-Nonce"),
            &self.method,
            &self.path,
            &self.header("X-Payments-Merchant"),
            &self.body,
        );
        fresh
            && self.header("X-Payments-Merchant") == SLUG
            && verify(SECRET, &message, &self.header("X-Payments-Signature"))
    }
}

/// Serves one request with `status` and `body`; answers what it saw.
async fn serve_once(status: u16, body: &'static str) -> (String, JoinHandle<Seen>) {
    let listener = match TcpListener::bind("127.0.0.1:0").await {
        Ok(listener) => listener,
        Err(error) => panic!("bind: {error}"),
    };
    let address = match listener.local_addr() {
        Ok(address) => address,
        Err(error) => panic!("addr: {error}"),
    };
    let handle = tokio::spawn(async move {
        let (mut socket, _) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(error) => panic!("accept: {error}"),
        };
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        let (head_end, content_length) = loop {
            let read = match socket.read(&mut chunk).await {
                Ok(read) => read,
                Err(error) => panic!("read: {error}"),
            };
            buffer.extend_from_slice(&chunk[..read]);
            if let Some(end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buffer[..end]).to_string();
                let length = head
                    .lines()
                    .find_map(|line| {
                        let (key, value) = line.split_once(':')?;
                        (key.trim().eq_ignore_ascii_case("content-length"))
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                break (end + 4, length);
            }
            if read == 0 {
                panic!("connection closed before the headers");
            }
        };
        while buffer.len() < head_end + content_length {
            let read = match socket.read(&mut chunk).await {
                Ok(read) => read,
                Err(error) => panic!("read body: {error}"),
            };
            if read == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..read]);
        }
        let head = String::from_utf8_lossy(&buffer[..head_end - 4]).to_string();
        let mut lines = head.lines();
        let request_line = lines.next().unwrap_or_default().to_string();
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_string();
        let path = parts.next().unwrap_or_default().to_string();
        let headers = lines
            .filter_map(|line| {
                let (key, value) = line.split_once(':')?;
                Some((key.trim().to_lowercase(), value.trim().to_string()))
            })
            .collect();
        let reply = format!(
            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        if let Err(error) = socket.write_all(reply.as_bytes()).await {
            panic!("write: {error}");
        }
        Seen {
            method,
            path,
            headers,
            body: buffer[head_end..head_end + content_length].to_vec(),
        }
    });
    (format!("http://{address}"), handle)
}

fn client(base_url: &str) -> PaymentsClient {
    let mut config = PaymentsConfig::new(base_url, SLUG, SECRET);
    config.timeout = Duration::from_secs(5);
    match PaymentsClient::new(config) {
        Ok(client) => client,
        Err(error) => panic!("client: {error}"),
    }
}

#[tokio::test]
async fn create_intent_is_signed_over_its_exact_body_and_parses_the_data() {
    let (base, server) = serve_once(
        201,
        r#"{"data":{"intent_id":"a2af5b58-9353-4b4c-bf8e-8be1cf1592e4","status":"checkout_ready","amount":{"minor":1299,"currency":"USD"},"checkout_url":"https://checkout.stripe.com/x","provider":"stripe","provider_reference":"cs_test_1","provider_transaction_id":null},"status":"success"}"#,
    )
    .await;
    let intent = client(&base)
        .create_intent(&CreateIntent {
            external_order_id: "order-1".into(),
            external_product_ref: "plan_basic".into(),
            external_user_ref: "company-1".into(),
            provider: Some("stripe".into()),
            provider_plan: Some("price_1".into()),
            return_url: Some("https://app-dev.turnosqr.com/plans?billing=return".into()),
            ..CreateIntent::default()
        })
        .await;
    let seen = match server.await {
        Ok(seen) => seen,
        Err(error) => panic!("server: {error}"),
    };
    assert_eq!(seen.method, "POST");
    assert_eq!(seen.path, "/v1/intents");
    assert!(seen.is_signed(), "the router would refuse this signature");
    let sent: serde_json::Value = match serde_json::from_slice(&seen.body) {
        Ok(sent) => sent,
        Err(error) => panic!("body: {error}"),
    };
    assert_eq!(sent["provider_plan"], "price_1");
    assert!(sent.get("amount").is_none(), "absent fields are not sent");

    let intent = match intent {
        Ok(intent) => intent,
        Err(error) => panic!("{error}"),
    };
    assert_eq!(intent.status, IntentStatus::CheckoutReady);
    assert_eq!(
        intent.checkout_url.as_deref(),
        Some("https://checkout.stripe.com/x")
    );
}

#[tokio::test]
async fn a_get_signs_the_empty_body() {
    let id = Uuid::new_v4();
    let (base, server) = serve_once(
        200,
        r#"{"data":{"intent_id":"a2af5b58-9353-4b4c-bf8e-8be1cf1592e4","status":"paid","provider":"stripe","provider_transaction_id":"sub_1"}}"#,
    )
    .await;
    let intent = client(&base).get_intent(id).await;
    let seen = match server.await {
        Ok(seen) => seen,
        Err(error) => panic!("server: {error}"),
    };
    assert_eq!(seen.method, "GET");
    assert_eq!(seen.path, format!("/v1/intents/{id}"));
    assert!(seen.body.is_empty());
    assert!(seen.is_signed());
    match intent {
        Ok(intent) => {
            assert_eq!(intent.status, IntentStatus::Paid);
            assert_eq!(intent.provider_transaction_id.as_deref(), Some("sub_1"));
        }
        Err(error) => panic!("{error}"),
    }
}

#[tokio::test]
async fn an_error_answer_keeps_the_routers_code_and_details() {
    let (base, server) = serve_once(
        422,
        r#"{"status":"error","code":422,"error_code":"VALIDATION_ERROR","details":"provider_plan price_x is not an active recurring price"}"#,
    )
    .await;
    let failure = client(&base).get_intent(Uuid::new_v4()).await;
    let _ = server.await;
    match failure {
        Err(PaymentsError::Rejected {
            status,
            error_code,
            details,
        }) => {
            assert_eq!(status, 422);
            assert_eq!(error_code.as_deref(), Some("VALIDATION_ERROR"));
            assert_eq!(
                details.as_deref(),
                Some("provider_plan price_x is not an active recurring price")
            );
        }
        other => panic!("expected a rejection, got {other:?}"),
    }
}

#[test]
fn only_transient_failures_are_retryable() {
    let rejected = |status| PaymentsError::Rejected {
        status,
        error_code: None,
        details: None,
    };
    assert!(PaymentsError::Unreachable("timeout".into()).is_retryable());
    assert!(rejected(503).is_retryable());
    assert!(rejected(429).is_retryable());
    assert!(!rejected(422).is_retryable());
    assert!(!rejected(401).is_retryable());
    assert!(!PaymentsError::InvalidResponse("x".into()).is_retryable());
}

const MIRROR_ID: &str = "9d1e0000-0000-4000-8000-000000000010";

/// A mirror as the router answers it, with `status`.
fn mirror(status: &str) -> String {
    format!(
        r#"{{"id":"{MIRROR_ID}","provider":"stripe","provider_subscription_id":"sub_1","provider_customer_id":"cus_1","external_user_ref":"company-1","external_order_id":"o","external_product_ref":"plan_basic","origin_intent_id":null,"price_ref":"price_basic","metered_item_id":null,"status":"{status}","current_period_start":"2026-11-01T00:00:00Z","current_period_end":"2026-12-01T00:00:00Z","cancel_at_period_end":false,"canceled_at":null,"ended_at":null,"trial_end":null,"version":3,"created_at":"2026-11-01T00:00:00Z","updated_at":"2026-11-15T00:00:00Z"}}"#
    )
}

/// `data` wrapping `json`, kept for the one-shot server.
fn answer(json: String) -> &'static str {
    Box::leak(format!(r#"{{"data":{json},"status":"success"}}"#).into_boxed_str())
}

fn mirror_id() -> Uuid {
    match Uuid::parse_str(MIRROR_ID) {
        Ok(id) => id,
        Err(error) => panic!("{error}"),
    }
}

async fn seen(server: JoinHandle<Seen>) -> Seen {
    match server.await {
        Ok(seen) => seen,
        Err(error) => panic!("server: {error}"),
    }
}

fn body_of(seen: &Seen) -> serde_json::Value {
    match serde_json::from_slice(&seen.body) {
        Ok(body) => body,
        Err(error) => panic!("body: {error}"),
    }
}

#[tokio::test]
async fn a_provider_subscription_is_read_with_a_signed_get() {
    let (base, server) = serve_once(200, answer(mirror("active"))).await;
    let read = client(&base).provider_subscription(mirror_id()).await;
    let seen = seen(server).await;
    assert_eq!(seen.method, "GET");
    assert_eq!(seen.path, format!("/v1/provider-subscriptions/{MIRROR_ID}"));
    assert!(seen.body.is_empty());
    assert!(seen.is_signed());
    match read {
        Ok(read) => {
            assert_eq!(read.status, ProviderSubscriptionStatus::Active);
            assert_eq!(read.version, 3);
        }
        Err(error) => panic!("{error}"),
    }
}

#[tokio::test]
async fn the_mirrors_of_a_customer_are_asked_with_the_ref_in_the_signed_path() {
    let (base, server) = serve_once(200, answer(format!("[{}]", mirror("trialing")))).await;
    let read = client(&base).provider_subscriptions_of("acme co/7").await;
    let seen = seen(server).await;
    assert_eq!(seen.method, "GET");
    assert_eq!(
        seen.path,
        "/v1/provider-subscriptions/by-user/acme%20co%2F7"
    );
    assert!(seen.is_signed(), "the ref must be inside the signed path");
    match read {
        Ok(read) => assert_eq!(read.len(), 1),
        Err(error) => panic!("{error}"),
    }
}

#[tokio::test]
async fn a_cancel_says_whether_it_waits_for_the_period_end() {
    let (base, server) = serve_once(200, answer(mirror("active"))).await;
    let read = client(&base)
        .cancel_provider_subscription(mirror_id(), true)
        .await;
    let seen = seen(server).await;
    assert_eq!(seen.method, "POST");
    assert_eq!(
        seen.path,
        format!("/v1/provider-subscriptions/{MIRROR_ID}/cancel")
    );
    assert!(seen.is_signed());
    assert_eq!(body_of(&seen), serde_json::json!({"at_period_end": true}));
    assert!(read.is_ok(), "{read:?}");
}

#[tokio::test]
async fn a_resume_posts_an_empty_object() {
    let (base, server) = serve_once(200, answer(mirror("active"))).await;
    let read = client(&base)
        .resume_provider_subscription(mirror_id())
        .await;
    let seen = seen(server).await;
    assert_eq!(seen.method, "POST");
    assert_eq!(
        seen.path,
        format!("/v1/provider-subscriptions/{MIRROR_ID}/resume")
    );
    assert!(seen.is_signed());
    assert_eq!(body_of(&seen), serde_json::json!({}));
    assert!(read.is_ok(), "{read:?}");
}

#[tokio::test]
async fn a_price_change_names_the_price_and_its_proration() {
    let (base, server) = serve_once(200, answer(mirror("active"))).await;
    let read = client(&base)
        .change_provider_price(mirror_id(), "price_standard", Proration::AlwaysInvoice)
        .await;
    let seen = seen(server).await;
    assert_eq!(seen.method, "POST");
    assert_eq!(
        seen.path,
        format!("/v1/provider-subscriptions/{MIRROR_ID}/change-price")
    );
    assert!(seen.is_signed());
    assert_eq!(
        body_of(&seen),
        serde_json::json!({"price_ref": "price_standard", "proration": "always_invoice"})
    );
    assert!(read.is_ok(), "{read:?}");
}

#[tokio::test]
async fn the_portal_url_comes_back_and_never_shows_in_debug() {
    let (base, server) = serve_once(
        200,
        answer(r#"{"url":"https://billing.stripe.com/p/session/test_secret"}"#.to_owned()),
    )
    .await;
    let portal = client(&base)
        .provider_portal(mirror_id(), "https://app-dev.turnosqr.com/#/plans")
        .await;
    let seen = seen(server).await;
    assert_eq!(seen.method, "POST");
    assert_eq!(
        seen.path,
        format!("/v1/provider-subscriptions/{MIRROR_ID}/portal")
    );
    assert!(seen.is_signed());
    assert_eq!(
        body_of(&seen),
        serde_json::json!({"return_url": "https://app-dev.turnosqr.com/#/plans"})
    );
    let portal = match portal {
        Ok(portal) => portal,
        Err(error) => panic!("{error}"),
    };
    assert_eq!(
        portal.url,
        "https://billing.stripe.com/p/session/test_secret"
    );
    assert!(!format!("{portal:?}").contains("test_secret"));
}

#[tokio::test]
async fn an_item_is_added_by_its_price() {
    let (base, server) = serve_once(200, answer(r#"{"item_id":"si_1"}"#.to_owned())).await;
    let added = client(&base).add_item(mirror_id(), "price_overage").await;
    let seen = seen(server).await;
    assert_eq!(seen.method, "POST");
    assert_eq!(
        seen.path,
        format!("/v1/provider-subscriptions/{MIRROR_ID}/items")
    );
    assert!(seen.is_signed());
    assert_eq!(
        body_of(&seen),
        serde_json::json!({"price_ref": "price_overage"})
    );
    match added {
        Ok(added) => assert_eq!(added.item_id, "si_1"),
        Err(error) => panic!("{error}"),
    }
}

#[tokio::test]
async fn usage_is_reported_in_one_batch_and_refusals_come_back_by_identifier() {
    let (base, server) = serve_once(
        200,
        answer(
            r#"{"accepted":1,"failed":[{"identifier":"turn-2","error":"meter not found"}]}"#
                .to_owned(),
        ),
    )
    .await;
    let events = [
        UsageEvent {
            meter_event: "turnosqr_overage".into(),
            value: 1,
            identifier: "turn-1".into(),
        },
        UsageEvent {
            meter_event: "turnosqr_overage".into(),
            value: 1,
            identifier: "turn-2".into(),
        },
    ];
    let report = client(&base).report_usage(mirror_id(), &events).await;
    let seen = seen(server).await;
    assert_eq!(seen.method, "POST");
    assert_eq!(
        seen.path,
        format!("/v1/provider-subscriptions/{MIRROR_ID}/usage")
    );
    assert!(seen.is_signed());
    assert_eq!(
        body_of(&seen)["events"][1]["identifier"],
        serde_json::json!("turn-2")
    );
    match report {
        Ok(report) => {
            assert_eq!(report.accepted, 1);
            assert_eq!(report.failed[0].identifier, "turn-2");
        }
        Err(error) => panic!("{error}"),
    }
}

#[tokio::test]
async fn the_price_catalog_is_read_with_a_signed_get() {
    let (base, server) = serve_once(
        200,
        answer(r#"[{"price_ref":"price_basic","product_ref":"prod_1","unit_amount_minor":1299,"currency":"usd","interval":"month","interval_count":1,"usage_type":"licensed","active":true,"metadata":{"plan_slug":"plan_basic"}}]"#.to_owned()),
    )
    .await;
    let prices = client(&base).provider_prices().await;
    let seen = seen(server).await;
    assert_eq!(seen.method, "GET");
    assert_eq!(seen.path, "/v1/provider-catalog/prices");
    assert!(seen.is_signed());
    match prices {
        Ok(prices) => {
            assert_eq!(prices[0].price_ref, "price_basic");
            assert_eq!(prices[0].metadata["plan_slug"], "plan_basic");
        }
        Err(error) => panic!("{error}"),
    }
}

fn adoption() -> AdoptProviderSubscription {
    AdoptProviderSubscription {
        provider: "stripe".into(),
        provider_subscription_id: "sub_1".into(),
        external_user_ref: "company-1".into(),
        external_order_id: "sub_1".into(),
        external_product_ref: "plan_basic".into(),
    }
}

#[tokio::test]
async fn an_adoption_posts_the_subscription_signed_and_parses_a_mirror_without_origin() {
    let (base, server) = serve_once(200, answer(mirror("active"))).await;
    let adopted = client(&base).adopt_provider_subscription(&adoption()).await;
    let seen = seen(server).await;
    assert_eq!(seen.method, "POST");
    assert_eq!(seen.path, "/v1/provider-subscriptions/adopt");
    assert!(seen.is_signed(), "the router would refuse this signature");
    assert_eq!(
        body_of(&seen),
        serde_json::json!({
            "provider": "stripe",
            "provider_subscription_id": "sub_1",
            "external_user_ref": "company-1",
            "external_order_id": "sub_1",
            "external_product_ref": "plan_basic",
        })
    );
    match adopted {
        Ok(adopted) => {
            assert_eq!(adopted.id, mirror_id());
            assert_eq!(adopted.origin_intent_id, None);
            assert_eq!(adopted.status, ProviderSubscriptionStatus::Active);
        }
        Err(error) => panic!("{error}"),
    }
}

#[tokio::test]
async fn an_adoption_of_another_customers_subscription_is_a_409_rejection() {
    let (base, server) = serve_once(
        409,
        r#"{"status":"error","code":409,"error_code":"CONFLICT","details":"sub_1 is already mirrored for another external_user_ref"}"#,
    )
    .await;
    let adopted = client(&base).adopt_provider_subscription(&adoption()).await;
    let _ = server.await;
    match adopted {
        Err(PaymentsError::Rejected {
            status, error_code, ..
        }) => {
            assert_eq!(status, 409);
            assert_eq!(error_code.as_deref(), Some("CONFLICT"));
        }
        other => panic!("expected a 409 rejection, got {other:?}"),
    }
}

/// A router subscription on a unit-priced plan, as the router answers it.
fn unit_subscription(units: u32, amount_minor: i64) -> String {
    format!(
        r#"{{"subscription_id":"{MIRROR_ID}","status":"active","cancel_reason":null,"external_user_ref":"company-1","external_plan_ref":"corporativo","plan_name":"Corporativo","amount":{{"minor":{amount_minor},"currency":"COP"}},"base_amount":{{"minor":69000000,"currency":"COP"}},"unit_amount":{{"minor":69000,"currency":"COP"}},"included_units":1000,"units":{units},"interval_unit":"month","interval_count":1,"current_period_start":null,"current_period_end":null,"next_charge_at":null,"failed_charges":0,"has_payment_method":true,"subscribe_url":null,"manage_url":null,"cancelled_at":null}}"#
    )
}

#[tokio::test]
async fn the_units_of_a_subscription_are_posted_signed_and_the_new_amount_comes_back() {
    let (base, server) = serve_once(200, answer(unit_subscription(1_500, 103_500_000))).await;
    let read = client(&base)
        .update_subscription_units(mirror_id(), 1_500)
        .await;
    let seen = seen(server).await;
    assert_eq!(seen.method, "POST");
    assert_eq!(seen.path, format!("/v1/subscriptions/{MIRROR_ID}/units"));
    assert!(seen.is_signed(), "the router would refuse this signature");
    assert_eq!(body_of(&seen), serde_json::json!({"units": 1500}));
    match read {
        Ok(read) => {
            assert_eq!(read.units, 1_500);
            assert_eq!(read.included_units, 1_000);
            assert_eq!(read.amount.minor, 103_500_000);
            assert_eq!(read.unit_amount.map(|unit| unit.minor), Some(69_000));
        }
        Err(error) => panic!("{error}"),
    }
}

#[tokio::test]
async fn a_subscription_is_opened_with_its_units_only_when_given() {
    let (base, server) = serve_once(201, answer(unit_subscription(1_200, 82_800_000))).await;
    let opened = client(&base)
        .create_subscription(&CreateSubscription {
            external_plan_ref: "corporativo".into(),
            external_user_ref: "company-1".into(),
            units: Some(1_200),
            ..CreateSubscription::default()
        })
        .await;
    let seen = seen(server).await;
    assert_eq!(seen.path, "/v1/subscriptions");
    assert!(seen.is_signed());
    assert_eq!(body_of(&seen)["units"], 1_200);
    assert!(opened.is_ok(), "{opened:?}");

    let without = match serde_json::to_value(CreateSubscription {
        external_plan_ref: "micro".into(),
        external_user_ref: "company-2".into(),
        ..CreateSubscription::default()
    }) {
        Ok(value) => value,
        Err(error) => panic!("{error}"),
    };
    assert!(without.get("units").is_none(), "absent units are not sent");
}

#[tokio::test]
async fn a_plan_charge_sends_its_quantity_only_when_given() {
    let (base, server) = serve_once(
        201,
        r#"{"data":{"intent_id":"a2af5b58-9353-4b4c-bf8e-8be1cf1592e4","status":"checkout_ready","amount":{"minor":2000,"currency":"USD"},"quantity":3,"checkout_url":"https://checkout.stripe.com/x","provider":"stripe"},"status":"success"}"#,
    )
    .await;
    let intent = client(&base)
        .create_intent(&CreateIntent {
            external_order_id: "family-1".into(),
            external_product_ref: "familia_mensual".into(),
            external_user_ref: "parent-1".into(),
            provider: Some("stripe".into()),
            provider_plan: Some("price_family".into()),
            quantity: Some(3),
            ..CreateIntent::default()
        })
        .await;
    let seen = seen(server).await;
    assert!(seen.is_signed());
    assert_eq!(body_of(&seen)["quantity"], 3);
    match intent {
        Ok(intent) => assert_eq!(intent.quantity, Some(3)),
        Err(error) => panic!("{error}"),
    }

    let without = serde_json::to_value(CreateIntent {
        provider_plan: Some("price_family".into()),
        ..CreateIntent::default()
    });
    match without {
        Ok(body) => assert!(
            body.get("quantity").is_none(),
            "an absent quantity was sent"
        ),
        Err(error) => panic!("{error}"),
    }
}

#[tokio::test]
async fn the_quantity_of_a_provider_subscription_is_posted_signed() {
    let with_quantity = mirror("active").replace(
        r#""price_ref":"price_basic","#,
        r#""price_ref":"price_basic","quantity":4,"#,
    );
    let (base, server) = serve_once(200, answer(with_quantity)).await;
    let read = client(&base)
        .set_provider_subscription_quantity(mirror_id(), 4)
        .await;
    let seen = seen(server).await;
    assert_eq!(seen.method, "POST");
    assert_eq!(
        seen.path,
        format!("/v1/provider-subscriptions/{MIRROR_ID}/quantity")
    );
    assert!(seen.is_signed());
    assert_eq!(body_of(&seen), serde_json::json!({ "quantity": 4 }));
    match read {
        Ok(mirror) => assert_eq!(mirror.quantity, Some(4)),
        Err(error) => panic!("{error}"),
    }
}

#[tokio::test]
async fn an_ended_subscription_refuses_a_quantity_with_a_409() {
    let (base, server) = serve_once(
        409,
        r#"{"status":"error","code":409,"error_code":"CONFLICT","message":"Conflict","details":"The subscription has ended: its quantity cannot change"}"#,
    )
    .await;
    let read = client(&base)
        .set_provider_subscription_quantity(mirror_id(), 2)
        .await;
    let _ = seen(server).await;
    assert!(read.is_err(), "{read:?}");
}

#[tokio::test]
async fn a_graduated_price_lists_its_tiers() {
    let (base, server) = serve_once(
        200,
        answer(r#"[{"price_ref":"price_family","product_ref":"prod_family","unit_amount_minor":null,"currency":"USD","interval":"month","interval_count":1,"usage_type":"licensed","active":true,"metadata":{"plan_slug":"familia_mensual"},"tiers":[{"up_to":1,"unit_amount_minor":1000},{"up_to":null,"unit_amount_minor":500}]},{"price_ref":"price_basic","product_ref":"prod_1","unit_amount_minor":1299,"currency":"USD","interval":"month","interval_count":1,"usage_type":"licensed","active":true,"metadata":{}}]"#.to_owned()),
    )
    .await;
    let prices = client(&base).provider_prices().await;
    let _ = seen(server).await;
    match prices {
        Ok(prices) => {
            assert_eq!(
                prices[0].tiers,
                vec![
                    PriceTier {
                        up_to: Some(1),
                        unit_amount_minor: Some(1_000)
                    },
                    PriceTier {
                        up_to: None,
                        unit_amount_minor: Some(500)
                    },
                ]
            );
            assert!(prices[1].tiers.is_empty(), "a per-unit price got tiers");
        }
        Err(error) => panic!("{error}"),
    }
}

/// A router subscription as the router answers it, in `status`.
fn router_subscription(status: &str, plan: &str) -> String {
    format!(
        r#"{{"subscription_id":"{MIRROR_ID}","status":"{status}","cancel_reason":null,"external_user_ref":"family:42","external_plan_ref":"{plan}","plan_name":"Familia","amount":{{"minor":3500000,"currency":"COP"}},"base_amount":{{"minor":3500000,"currency":"COP"}},"unit_amount":{{"minor":1500000,"currency":"COP"}},"included_units":1,"units":1,"interval_unit":"month","interval_count":1,"current_period_start":null,"current_period_end":"2026-12-31T15:00:00Z","next_charge_at":null,"failed_charges":0,"has_payment_method":true,"subscribe_url":null,"manage_url":"https://payment.example/v1/billing/manage/x","cancelled_at":null}}"#
    )
}

#[tokio::test]
async fn a_plan_change_posts_the_plan_signed() {
    let (base, server) = serve_once(
        200,
        answer(router_subscription("active", "familia_semanal")),
    )
    .await;
    let read = client(&base)
        .change_subscription_plan(mirror_id(), "familia_semanal")
        .await;
    let seen = seen(server).await;
    assert_eq!(seen.method, "POST");
    assert_eq!(seen.path, format!("/v1/subscriptions/{MIRROR_ID}/plan"));
    assert!(seen.is_signed(), "the router would refuse this signature");
    assert_eq!(
        body_of(&seen),
        serde_json::json!({"external_plan_ref": "familia_semanal"})
    );
    match read {
        Ok(read) => assert_eq!(read.external_plan_ref, "familia_semanal"),
        Err(error) => panic!("{error}"),
    }
}

#[tokio::test]
async fn a_router_resume_posts_an_empty_object() {
    let (base, server) = serve_once(
        200,
        answer(router_subscription("active", "familia_mensual")),
    )
    .await;
    let read = client(&base).resume_subscription(mirror_id()).await;
    let seen = seen(server).await;
    assert_eq!(seen.method, "POST");
    assert_eq!(seen.path, format!("/v1/subscriptions/{MIRROR_ID}/resume"));
    assert!(seen.is_signed());
    assert_eq!(body_of(&seen), serde_json::json!({}));
    assert!(read.is_ok(), "{read:?}");
}

#[tokio::test]
async fn a_resume_that_cannot_happen_is_a_409_not_resumable() {
    let (base, server) = serve_once(
        409,
        r#"{"status":"error","code":409,"error_code":"CONFLICT","message":"Conflict","details":"not_resumable: its paid period has ended"}"#,
    )
    .await;
    let read = client(&base).resume_subscription(mirror_id()).await;
    let _ = seen(server).await;
    match read {
        Err(PaymentsError::Rejected {
            status, details, ..
        }) => {
            assert_eq!(status, 409);
            assert!(details.is_some_and(|d| d.starts_with("not_resumable")));
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_router_cancel_says_whether_it_is_immediate() {
    for immediate in [true, false] {
        let (base, server) = serve_once(
            200,
            answer(router_subscription("cancelled", "familia_mensual")),
        )
        .await;
        let read = client(&base)
            .cancel_subscription(mirror_id(), immediate)
            .await;
        let seen = seen(server).await;
        assert_eq!(seen.method, "POST");
        assert_eq!(seen.path, format!("/v1/subscriptions/{MIRROR_ID}/cancel"));
        assert!(seen.is_signed());
        assert_eq!(body_of(&seen), serde_json::json!({"immediate": immediate}));
        assert!(read.is_ok(), "{read:?}");
    }
}

#[tokio::test]
async fn the_subscriptions_of_a_customer_are_asked_with_the_ref_in_the_signed_path() {
    let items = format!(
        r#"{{"items":[{},{}]}}"#,
        router_subscription("incomplete", "familia_semanal"),
        router_subscription("cancelled", "familia_mensual")
    );
    let (base, server) = serve_once(200, answer(items)).await;
    let read = client(&base).subscriptions_of("family:42").await;
    let seen = seen(server).await;
    assert_eq!(seen.method, "GET");
    assert_eq!(seen.path, "/v1/subscriptions/by-user/family%3A42");
    assert!(seen.body.is_empty());
    assert!(seen.is_signed(), "the ref must be inside the signed path");
    match read {
        Ok(read) => {
            assert_eq!(read.len(), 2);
            assert_eq!(read[0].external_plan_ref, "familia_semanal");
        }
        Err(error) => panic!("{error}"),
    }
}

/// A router subscription with a plan change scheduled for its next charge.
fn scheduled_router_subscription(current: &str, upcoming: &str) -> String {
    router_subscription("active", current).replace(
        r#""cancelled_at":null}"#,
        &format!(
            r#""cancelled_at":null,"upcoming_plan_ref":"{upcoming}","upcoming_from":"2026-12-31T15:00:00Z"}}"#
        ),
    )
}

#[tokio::test]
async fn a_scheduled_plan_change_posts_the_plan_at_the_period_end_and_reads_it_back() {
    let (base, server) = serve_once(
        200,
        answer(scheduled_router_subscription(
            "familia_mensual",
            "familia_semanal",
        )),
    )
    .await;
    let read = client(&base)
        .schedule_subscription_plan(mirror_id(), "familia_semanal")
        .await;
    let seen = seen(server).await;
    assert_eq!(seen.method, "POST");
    assert_eq!(seen.path, format!("/v1/subscriptions/{MIRROR_ID}/plan"));
    assert!(seen.is_signed(), "the router would refuse this signature");
    assert_eq!(
        body_of(&seen),
        serde_json::json!({"external_plan_ref": "familia_semanal", "at": "period_end"})
    );
    match read {
        Ok(read) => {
            assert_eq!(read.external_plan_ref, "familia_mensual", "the plan stays");
            assert_eq!(read.upcoming_plan_ref.as_deref(), Some("familia_semanal"));
            assert!(read.upcoming_from.is_some());
        }
        Err(error) => panic!("{error}"),
    }
}

#[tokio::test]
async fn a_subscription_from_an_older_router_has_nothing_scheduled() {
    let (base, server) = serve_once(
        200,
        answer(router_subscription("active", "familia_mensual")),
    )
    .await;
    let read = client(&base).get_subscription(mirror_id()).await;
    let _ = seen(server).await;
    match read {
        Ok(read) => {
            assert_eq!(read.upcoming_plan_ref, None);
            assert_eq!(read.upcoming_from, None);
        }
        Err(error) => panic!("{error}"),
    }
}

#[tokio::test]
async fn a_cancellation_for_the_customer_says_so_and_whether_it_is_immediate() {
    for immediate in [false, true] {
        let (base, server) = serve_once(
            200,
            answer(router_subscription("cancelled", "familia_mensual")),
        )
        .await;
        let read = client(&base)
            .cancel_subscription_for_customer(mirror_id(), immediate)
            .await;
        let seen = seen(server).await;
        assert_eq!(seen.path, format!("/v1/subscriptions/{MIRROR_ID}/cancel"));
        assert!(seen.is_signed());
        assert_eq!(
            body_of(&seen),
            serde_json::json!({"immediate": immediate, "on_behalf_of": "customer"})
        );
        assert!(read.is_ok(), "{read:?}");
    }
}

/// An extra unit charge as the router answers it.
fn extra_charge(status: &str, message: &str) -> String {
    format!(
        r#"{{"intent_id":"{MIRROR_ID}","status":"{status}","amount":{{"minor":1500000,"currency":"COP"}},"units":1,"message":{message}}}"#
    )
}

#[tokio::test]
async fn an_extra_unit_charge_posts_the_units_and_the_key_signed() {
    let (base, server) = serve_once(200, answer(extra_charge("paid", "null"))).await;
    let read = client(&base)
        .charge_extra_units(mirror_id(), 1, "extra:student-7:1767193200")
        .await;
    let seen = seen(server).await;
    assert_eq!(seen.method, "POST");
    assert_eq!(
        seen.path,
        format!("/v1/subscriptions/{MIRROR_ID}/extra-unit-charge")
    );
    assert!(seen.is_signed());
    assert_eq!(
        body_of(&seen),
        serde_json::json!({"units": 1, "idempotency_key": "extra:student-7:1767193200"})
    );
    match read {
        Ok(read) => {
            assert_eq!(read.status, ExtraChargeStatus::Paid);
            assert_eq!(read.amount.minor, 1_500_000);
            assert_eq!(read.message, None);
        }
        Err(error) => panic!("{error}"),
    }
}

#[tokio::test]
async fn a_rejected_or_pending_extra_charge_is_an_answer_not_an_error() {
    for (status, expected, message) in [
        (
            "rejected",
            ExtraChargeStatus::Rejected,
            r#""Fondos insuficientes""#,
        ),
        ("pending", ExtraChargeStatus::Pending, "null"),
    ] {
        let (base, server) = serve_once(200, answer(extra_charge(status, message))).await;
        let read = client(&base)
            .charge_extra_units(mirror_id(), 1, "key-1")
            .await;
        let _ = seen(server).await;
        match read {
            Ok(read) => assert_eq!(read.status, expected),
            Err(error) => panic!("{error}"),
        }
    }
}

#[tokio::test]
async fn a_refused_extra_charge_keeps_the_routers_reason() {
    let (base, server) = serve_once(
        409,
        r#"{"status":"error","code":409,"error_code":"CONFLICT","message":"Conflict","details":"extra_charge_refused: the subscription is in its free trial"}"#,
    )
    .await;
    let read = client(&base)
        .charge_extra_units(mirror_id(), 1, "key-1")
        .await;
    let _ = seen(server).await;
    match read {
        Err(PaymentsError::Rejected {
            status, details, ..
        }) => {
            assert_eq!(status, 409);
            assert!(details.is_some_and(|d| d.starts_with("extra_charge_refused")));
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_provider_price_is_scheduled_by_its_price_and_reads_back_the_upcoming_one() {
    let scheduled = mirror("active").replace(
        r#""updated_at":"2026-11-15T00:00:00Z"}"#,
        r#""updated_at":"2026-11-15T00:00:00Z","upcoming_price_ref":"price_weekly","upcoming_from":"2026-12-01T00:00:00Z"}"#,
    );
    let (base, server) = serve_once(200, answer(scheduled)).await;
    let read = client(&base)
        .schedule_provider_price(mirror_id(), "price_weekly")
        .await;
    let seen = seen(server).await;
    assert_eq!(seen.method, "POST");
    assert_eq!(
        seen.path,
        format!("/v1/provider-subscriptions/{MIRROR_ID}/schedule-price")
    );
    assert!(seen.is_signed());
    assert_eq!(
        body_of(&seen),
        serde_json::json!({"price_ref": "price_weekly"})
    );
    match read {
        Ok(read) => {
            assert_eq!(read.price_ref.as_deref(), Some("price_basic"));
            assert_eq!(read.upcoming_price_ref.as_deref(), Some("price_weekly"));
            assert!(read.upcoming_from.is_some());
        }
        Err(error) => panic!("{error}"),
    }
}

#[tokio::test]
async fn a_provider_extra_unit_charge_posts_the_units_and_the_key_signed() {
    let (base, server) = serve_once(200, answer(extra_charge("paid", "null"))).await;
    let read = client(&base)
        .charge_provider_extra_units(mirror_id(), 2, "key-2")
        .await;
    let seen = seen(server).await;
    assert_eq!(
        seen.path,
        format!("/v1/provider-subscriptions/{MIRROR_ID}/extra-unit-charge")
    );
    assert!(seen.is_signed());
    assert_eq!(
        body_of(&seen),
        serde_json::json!({"units": 2, "idempotency_key": "key-2"})
    );
    assert!(read.is_ok(), "{read:?}");
}

#[tokio::test]
async fn a_checkout_is_withdrawn_with_a_signed_post_and_answers_the_intent() {
    let id = Uuid::new_v4();
    let (base, server) = serve_once(
        200,
        r#"{"data":{"intent_id":"a2af5b58-9353-4b4c-bf8e-8be1cf1592e4","status":"expired","provider":"stripe"}}"#,
    )
    .await;
    let intent = client(&base).cancel_intent(id).await;
    let seen = seen(server).await;
    assert_eq!(seen.method, "POST");
    assert_eq!(seen.path, format!("/v1/intents/{id}/cancel"));
    assert!(seen.is_signed());
    assert_eq!(body_of(&seen), serde_json::json!({}));
    match intent {
        Ok(intent) => assert_eq!(intent.status, IntentStatus::Expired),
        Err(error) => panic!("{error}"),
    }
}

#[tokio::test]
async fn a_paid_checkout_is_not_withdrawn() {
    let (base, server) = serve_once(
        409,
        r#"{"error_code":"checkout_not_cancellable","details":"checkout_not_cancellable: the intent is paid"}"#,
    )
    .await;
    let refused = client(&base).cancel_intent(Uuid::new_v4()).await;
    let _ = seen(server).await;
    match refused {
        Err(PaymentsError::Rejected {
            status, error_code, ..
        }) => {
            assert_eq!(status, 409);
            assert_eq!(error_code.as_deref(), Some("checkout_not_cancellable"));
        }
        other => panic!("{other:?}"),
    }
}
