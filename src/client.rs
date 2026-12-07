//! The router over HTTPS: every request signed as the merchant
//! (`llms.txt` §2). Depend on [`PaymentsGateway`] to swap it for a fake in
//! tests.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use reqwest::Method;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use uuid::Uuid;

use crate::error::PaymentsError;
use crate::model::{
    AddedItem, AdoptProviderSubscription, CreateIntent, CreateSubscription, ExtraUnitCharge,
    Intent, Plan, PortalSession, Proration, ProviderPrice, ProviderSubscription, Subscription,
    UsageEvent, UsageReport,
};
use crate::notice::{MERCHANT_HEADER, NONCE_HEADER, SIGNATURE_HEADER, TIMESTAMP_HEADER};
use crate::signature::{build_message, sign};

/// Who the client signs as, and where the router is.
#[derive(Clone, PartialEq, Eq)]
pub struct PaymentsConfig {
    /// Base URL of the router, without a trailing `/`.
    pub base_url: String,
    /// The merchant's slug at the router.
    pub merchant_slug: String,
    /// The merchant's `hmac_secret`.
    pub hmac_secret: String,
    /// Per-request timeout.
    pub timeout: Duration,
}

impl PaymentsConfig {
    pub fn new(base_url: &str, merchant_slug: &str, hmac_secret: &str) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_owned(),
            merchant_slug: merchant_slug.trim().to_owned(),
            hmac_secret: hmac_secret.to_owned(),
            timeout: Duration::from_secs(15),
        }
    }
}

impl fmt::Debug for PaymentsConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PaymentsConfig")
            .field("base_url", &self.base_url)
            .field("merchant_slug", &self.merchant_slug)
            .field("hmac_secret", &"[redacted]")
            .finish()
    }
}

/// What a merchant asks the router.
#[async_trait]
pub trait PaymentsGateway: Send + Sync {
    /// Creates a charge (`POST /v1/intents`).
    async fn create_intent(&self, intent: &CreateIntent) -> Result<Intent, PaymentsError>;
    /// The intent as the router has it now (the only source of truth).
    async fn get_intent(&self, intent_id: Uuid) -> Result<Intent, PaymentsError>;
    /// Withdraws a checkout the customer has not paid
    /// (`POST /v1/intents/{id}/cancel`, router 0.14+): the provider's page
    /// is closed (a Stripe Checkout Session is expired) and the intent ends
    /// `expired`, which frees its `external_order_id`. One already `expired`
    /// or `rejected` answers as it is. `409` when the customer paid, is
    /// paying, or the charge is held for review: nothing was withdrawn,
    /// and its notice settles it.
    async fn cancel_intent(&self, intent_id: Uuid) -> Result<Intent, PaymentsError>;
    /// Opens a router subscription (`POST /v1/subscriptions`, ePayco).
    async fn create_subscription(
        &self,
        subscription: &CreateSubscription,
    ) -> Result<Subscription, PaymentsError>;
    /// A router subscription as it is now.
    async fn get_subscription(&self, subscription_id: Uuid) -> Result<Subscription, PaymentsError>;
    /// Stops a router subscription's charges
    /// (`POST /v1/subscriptions/{id}/cancel`). With `immediate: false` it
    /// stays paid until `current_period_end`; with `immediate: true` the
    /// paid period ends now (`current_period_end` = now), also on one already
    /// cancelled. A setup still `incomplete` is cancelled either way.
    async fn cancel_subscription(
        &self,
        subscription_id: Uuid,
        immediate: bool,
    ) -> Result<Subscription, PaymentsError>;
    /// Moves a router subscription to another active plan of the merchant
    /// in the same currency, from the next charge
    /// (`POST /v1/subscriptions/{id}/plan`): the paid period stays, the units
    /// are kept and the next period follows the new plan. `409` cancelled
    /// or a charge settling (`charge_in_progress`, retry later); `422` an
    /// unknown or inactive plan, or another currency.
    async fn change_subscription_plan(
        &self,
        subscription_id: Uuid,
        external_plan_ref: &str,
    ) -> Result<Subscription, PaymentsError>;
    /// Schedules the move of a router subscription to another active plan
    /// for its next charge (`POST /v1/subscriptions/{id}/plan` with
    /// `"at": "period_end"`): it keeps its plan, price and billing day until
    /// then, nothing is charged or prorated now, and the answer shows the
    /// change in `upcoming_plan_ref` / `upcoming_from`. Its current plan
    /// withdraws a scheduled change; another plan replaces it. Same errors
    /// as [`PaymentsGateway::change_subscription_plan`].
    async fn schedule_subscription_plan(
        &self,
        subscription_id: Uuid,
        external_plan_ref: &str,
    ) -> Result<Subscription, PaymentsError>;
    /// Cancels a router subscription because its customer asked the
    /// merchant to (`POST /v1/subscriptions/{id}/cancel` with
    /// `"on_behalf_of": "customer"`): `cancel_reason` is
    /// `customer_request` and, unlike a cancellation from the customer's
    /// manage link, it can be resumed while the paid period lasts.
    /// `immediate` as in [`PaymentsGateway::cancel_subscription`].
    async fn cancel_subscription_for_customer(
        &self,
        subscription_id: Uuid,
        immediate: bool,
    ) -> Result<Subscription, PaymentsError>;
    /// Charges now, once, `units` more units at the subscription's unit
    /// price with its card (`POST /v1/subscriptions/{id}/extra-unit-charge`),
    /// without touching its period nor its units (raise them, from the next
    /// charge, with [`PaymentsGateway::update_subscription_units`]). The same
    /// `idempotency_key` answers the first charge's outcome and never
    /// charges again. `409 extra_charge_refused` when it is not active, is
    /// in its free trial or has no card; `503 charge_not_attempted` when the
    /// provider could not be reached (nothing charged: send it again).
    async fn charge_extra_units(
        &self,
        subscription_id: Uuid,
        units: u32,
        idempotency_key: &str,
    ) -> Result<ExtraUnitCharge, PaymentsError>;
    /// Resumes a cancelled router subscription whose paid period has not
    /// ended and that keeps its card (`POST /v1/subscriptions/{id}/resume`):
    /// it is active again and the next charge is at `current_period_end`.
    /// Anything else is a `409` whose details start with `not_resumable`.
    async fn resume_subscription(
        &self,
        subscription_id: Uuid,
    ) -> Result<Subscription, PaymentsError>;
    /// Every router subscription of the merchant for `external_user_ref`,
    /// newest first (`GET /v1/subscriptions/by-user/{external_user_ref}`):
    /// what recovers an activation whose notice was lost.
    async fn subscriptions_of(
        &self,
        external_user_ref: &str,
    ) -> Result<Vec<Subscription>, PaymentsError>;
    /// Sets the units of a router subscription whose plan has unit pricing
    /// (`POST /v1/subscriptions/{id}/units`). They apply from the next
    /// charge, never mid-period; the same units again change nothing, so a
    /// retry is safe.
    async fn update_subscription_units(
        &self,
        subscription_id: Uuid,
        units: u32,
    ) -> Result<Subscription, PaymentsError>;
    /// The merchant's active plans (`GET /v1/plans`).
    async fn list_plans(&self) -> Result<Vec<Plan>, PaymentsError>;
}

/// The router over HTTPS.
pub struct PaymentsClient {
    http: reqwest::Client,
    config: PaymentsConfig,
}

impl PaymentsClient {
    pub fn new(config: PaymentsConfig) -> Result<Self, PaymentsError> {
        let http = reqwest::Client::builder()
            .timeout(config.timeout)
            .build()
            .map_err(|failure| PaymentsError::Config(failure.to_string()))?;
        Ok(Self { http, config })
    }

    /// `method path` with `body`, signed; the `data` of the answer.
    async fn call<B: Serialize + ?Sized, T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&B>,
    ) -> Result<T, PaymentsError> {
        let bytes = match body {
            Some(body) => serde_json::to_vec(body)
                .map_err(|failure| PaymentsError::Config(failure.to_string()))?,
            None => Vec::new(),
        };
        let timestamp = Utc::now().timestamp().to_string();
        let nonce = Uuid::new_v4().simple().to_string();
        let message = build_message(
            &timestamp,
            &nonce,
            method.as_str(),
            path,
            &self.config.merchant_slug,
            &bytes,
        );
        let signature = sign(&self.config.hmac_secret, &message)
            .ok_or_else(|| PaymentsError::Config("unusable hmac key".to_owned()))?;

        let mut request = self
            .http
            .request(method, format!("{}{path}", self.config.base_url))
            .header(MERCHANT_HEADER, &self.config.merchant_slug)
            .header(TIMESTAMP_HEADER, timestamp)
            .header(NONCE_HEADER, nonce)
            .header(SIGNATURE_HEADER, signature);
        if body.is_some() {
            request = request
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(bytes);
        }
        let response = request
            .send()
            .await
            .map_err(|failure| PaymentsError::Unreachable(failure.to_string()))?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|failure| PaymentsError::Unreachable(failure.to_string()))?;
        if !status.is_success() {
            return Err(rejection(status.as_u16(), &text));
        }
        let envelope: Value = serde_json::from_str(&text)
            .map_err(|failure| PaymentsError::InvalidResponse(failure.to_string()))?;
        let data = envelope
            .get("data")
            .cloned()
            .ok_or_else(|| PaymentsError::InvalidResponse("no `data` in the answer".to_owned()))?;
        serde_json::from_value(data)
            .map_err(|failure| PaymentsError::InvalidResponse(failure.to_string()))
    }
}

/// The error of an answer: the router's JSON error body when there is one
/// (`error_code`, `details`), else the plain text as details.
fn rejection(status: u16, text: &str) -> PaymentsError {
    let body: Option<Value> = serde_json::from_str(text).ok();
    let field = |name: &str| {
        body.as_ref()
            .and_then(|body| body.get(name))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let details = field("details")
        .or_else(|| field("message"))
        .or_else(|| (!text.trim().is_empty()).then(|| text.trim().to_owned()));
    PaymentsError::Rejected {
        status,
        error_code: field("error_code"),
        details,
    }
}

#[async_trait]
impl PaymentsGateway for PaymentsClient {
    async fn create_intent(&self, intent: &CreateIntent) -> Result<Intent, PaymentsError> {
        self.call(Method::POST, "/v1/intents", Some(intent)).await
    }

    async fn get_intent(&self, intent_id: Uuid) -> Result<Intent, PaymentsError> {
        self.call::<(), _>(Method::GET, &format!("/v1/intents/{intent_id}"), None)
            .await
    }

    async fn cancel_intent(&self, intent_id: Uuid) -> Result<Intent, PaymentsError> {
        self.call(
            Method::POST,
            &format!("/v1/intents/{intent_id}/cancel"),
            Some(&serde_json::json!({})),
        )
        .await
    }

    async fn create_subscription(
        &self,
        subscription: &CreateSubscription,
    ) -> Result<Subscription, PaymentsError> {
        self.call(Method::POST, "/v1/subscriptions", Some(subscription))
            .await
    }

    async fn get_subscription(&self, subscription_id: Uuid) -> Result<Subscription, PaymentsError> {
        self.call::<(), _>(
            Method::GET,
            &format!("/v1/subscriptions/{subscription_id}"),
            None,
        )
        .await
    }

    async fn cancel_subscription(
        &self,
        subscription_id: Uuid,
        immediate: bool,
    ) -> Result<Subscription, PaymentsError> {
        self.call(
            Method::POST,
            &format!("/v1/subscriptions/{subscription_id}/cancel"),
            Some(&ImmediateBody { immediate }),
        )
        .await
    }

    async fn change_subscription_plan(
        &self,
        subscription_id: Uuid,
        external_plan_ref: &str,
    ) -> Result<Subscription, PaymentsError> {
        self.call(
            Method::POST,
            &format!("/v1/subscriptions/{subscription_id}/plan"),
            Some(&PlanBody { external_plan_ref }),
        )
        .await
    }

    async fn schedule_subscription_plan(
        &self,
        subscription_id: Uuid,
        external_plan_ref: &str,
    ) -> Result<Subscription, PaymentsError> {
        self.call(
            Method::POST,
            &format!("/v1/subscriptions/{subscription_id}/plan"),
            Some(&ScheduledPlanBody {
                external_plan_ref,
                at: PERIOD_END,
            }),
        )
        .await
    }

    async fn cancel_subscription_for_customer(
        &self,
        subscription_id: Uuid,
        immediate: bool,
    ) -> Result<Subscription, PaymentsError> {
        self.call(
            Method::POST,
            &format!("/v1/subscriptions/{subscription_id}/cancel"),
            Some(&CustomerCancelBody {
                immediate,
                on_behalf_of: CUSTOMER,
            }),
        )
        .await
    }

    async fn charge_extra_units(
        &self,
        subscription_id: Uuid,
        units: u32,
        idempotency_key: &str,
    ) -> Result<ExtraUnitCharge, PaymentsError> {
        self.call(
            Method::POST,
            &format!("/v1/subscriptions/{subscription_id}/extra-unit-charge"),
            Some(&ExtraUnitsBody {
                units,
                idempotency_key,
            }),
        )
        .await
    }

    async fn resume_subscription(
        &self,
        subscription_id: Uuid,
    ) -> Result<Subscription, PaymentsError> {
        self.call(
            Method::POST,
            &format!("/v1/subscriptions/{subscription_id}/resume"),
            Some(&EmptyBody {}),
        )
        .await
    }

    async fn subscriptions_of(
        &self,
        external_user_ref: &str,
    ) -> Result<Vec<Subscription>, PaymentsError> {
        let path = format!(
            "/v1/subscriptions/by-user/{}",
            path_segment(external_user_ref)
        );
        let page: SubscriptionItems = self.call::<(), _>(Method::GET, &path, None).await?;
        Ok(page.items)
    }

    async fn update_subscription_units(
        &self,
        subscription_id: Uuid,
        units: u32,
    ) -> Result<Subscription, PaymentsError> {
        self.call(
            Method::POST,
            &format!("/v1/subscriptions/{subscription_id}/units"),
            Some(&UnitsBody { units }),
        )
        .await
    }

    async fn list_plans(&self) -> Result<Vec<Plan>, PaymentsError> {
        self.call::<(), _>(Method::GET, "/v1/plans", None).await
    }
}

#[derive(Serialize)]
struct UnitsBody {
    units: u32,
}

#[derive(Serialize)]
struct ImmediateBody {
    immediate: bool,
}

#[derive(Serialize)]
struct PlanBody<'a> {
    external_plan_ref: &'a str,
}

/// `at` of a plan change scheduled for the end of the paid period.
const PERIOD_END: &str = "period_end";
/// `on_behalf_of` of a cancellation the customer asked for.
const CUSTOMER: &str = "customer";

#[derive(Serialize)]
struct ScheduledPlanBody<'a> {
    external_plan_ref: &'a str,
    at: &'static str,
}

#[derive(Serialize)]
struct CustomerCancelBody {
    immediate: bool,
    on_behalf_of: &'static str,
}

#[derive(Serialize)]
struct ExtraUnitsBody<'a> {
    units: u32,
    idempotency_key: &'a str,
}

#[derive(Serialize)]
struct PriceBody<'a> {
    price_ref: &'a str,
}

/// `{"items": [...]}` of the router's listing of one customer.
#[derive(serde::Deserialize)]
struct SubscriptionItems {
    items: Vec<Subscription>,
}

/// What a merchant asks the router about the subscriptions a provider
/// manages itself (Stripe, with `provider_plan`): the router keeps their
/// mirror and passes each operation on to the provider, so the merchant
/// never holds the provider's keys. Its own trait, so a fake of
/// [`PaymentsGateway`] keeps compiling.
#[async_trait]
pub trait ProviderSubscriptions: Send + Sync {
    /// The mirror as the router has it now.
    async fn provider_subscription(&self, id: Uuid) -> Result<ProviderSubscription, PaymentsError>;
    /// The mirrors of one customer, live ones first.
    async fn provider_subscriptions_of(
        &self,
        external_user_ref: &str,
    ) -> Result<Vec<ProviderSubscription>, PaymentsError>;
    /// Ends it now, or at `current_period_end` when `at_period_end`.
    async fn cancel_provider_subscription(
        &self,
        id: Uuid,
        at_period_end: bool,
    ) -> Result<ProviderSubscription, PaymentsError>;
    /// Undoes a scheduled end.
    async fn resume_provider_subscription(
        &self,
        id: Uuid,
    ) -> Result<ProviderSubscription, PaymentsError>;
    /// Moves the base item (never the metered one) to `price_ref`.
    async fn change_provider_price(
        &self,
        id: Uuid,
        price_ref: &str,
        proration: Proration,
    ) -> Result<ProviderSubscription, PaymentsError>;
    /// Moves the base item to `price_ref` at the end of the paid period
    /// (`POST /v1/provider-subscriptions/{id}/schedule-price`): another
    /// interval or another plan, nothing charged now and nothing prorated
    /// (a provider schedule). The answer shows it in `upcoming_price_ref` /
    /// `upcoming_from`. The price it bills now withdraws a scheduled change.
    /// `409` when it ended or ends with its period.
    async fn schedule_provider_price(
        &self,
        id: Uuid,
        price_ref: &str,
    ) -> Result<ProviderSubscription, PaymentsError>;
    /// Charges now, once, the price of `units` more units of the plan with
    /// the subscription's card (an invoice of one line at the provider;
    /// `POST /v1/provider-subscriptions/{id}/extra-unit-charge`), without
    /// touching its period, its quantity nor its next invoice. Ask it before
    /// raising the quantity (a graduated plan's next unit is priced at the
    /// current quantity). The same `idempotency_key` never charges twice.
    /// `409 extra_charge_refused` when it is not active (a trial included)
    /// or ends with its period.
    async fn charge_provider_extra_units(
        &self,
        id: Uuid,
        units: u32,
        idempotency_key: &str,
    ) -> Result<ExtraUnitCharge, PaymentsError>;
    /// Sets how many units of the plan the base item bills (1 to 100,000),
    /// without proration: the provider bills it from the next period. The
    /// quantity it already has changes nothing and never reaches the
    /// provider, so a retry is safe. `409` (a rejection) when it ended.
    async fn set_provider_subscription_quantity(
        &self,
        id: Uuid,
        quantity: u32,
    ) -> Result<ProviderSubscription, PaymentsError>;
    /// A provider page where the customer manages it; back to `return_url`.
    async fn provider_portal(
        &self,
        id: Uuid,
        return_url: &str,
    ) -> Result<PortalSession, PaymentsError>;
    /// Adds an item of `price_ref` (a metered price); the one already there
    /// when it has it.
    async fn add_item(&self, id: Uuid, price_ref: &str) -> Result<AddedItem, PaymentsError>;
    /// Reports metered usage (1 to 100 events).
    async fn report_usage(
        &self,
        id: Uuid,
        events: &[UsageEvent],
    ) -> Result<UsageReport, PaymentsError>;
    /// The merchant's prices at the provider.
    async fn provider_prices(&self) -> Result<Vec<ProviderPrice>, PaymentsError>;
    /// Registers the mirror of a subscription opened on the merchant's own
    /// provider account before the router; answers it (`origin_intent_id`
    /// null). Idempotent for the same `external_user_ref`.
    async fn adopt_provider_subscription(
        &self,
        request: &AdoptProviderSubscription,
    ) -> Result<ProviderSubscription, PaymentsError>;
}

/// `value` as one path segment: every byte but the unreserved ones
/// (`A-Z a-z 0-9 - . _ ~`) percent-encoded, so the router signs and reads
/// the same path.
fn path_segment(value: &str) -> String {
    value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                char::from(byte).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}

/// The path of the mirror `id`, with `action` after it when there is one.
fn mirror_path(id: Uuid, action: Option<&str>) -> String {
    match action {
        Some(action) => format!("/v1/provider-subscriptions/{id}/{action}"),
        None => format!("/v1/provider-subscriptions/{id}"),
    }
}

#[derive(Serialize)]
struct CancelBody {
    at_period_end: bool,
}

#[derive(Serialize)]
struct ChangePriceBody<'a> {
    price_ref: &'a str,
    proration: Proration,
}

#[derive(Serialize)]
struct QuantityBody {
    quantity: u32,
}

#[derive(Serialize)]
struct PortalBody<'a> {
    return_url: &'a str,
}

#[derive(Serialize)]
struct ItemBody<'a> {
    price_ref: &'a str,
}

#[derive(Serialize)]
struct UsageBody<'a> {
    events: &'a [UsageEvent],
}

#[derive(Serialize)]
struct EmptyBody {}

#[async_trait]
impl ProviderSubscriptions for PaymentsClient {
    async fn provider_subscription(&self, id: Uuid) -> Result<ProviderSubscription, PaymentsError> {
        self.call::<(), _>(Method::GET, &mirror_path(id, None), None)
            .await
    }

    async fn provider_subscriptions_of(
        &self,
        external_user_ref: &str,
    ) -> Result<Vec<ProviderSubscription>, PaymentsError> {
        let path = format!(
            "/v1/provider-subscriptions/by-user/{}",
            path_segment(external_user_ref)
        );
        self.call::<(), _>(Method::GET, &path, None).await
    }

    async fn cancel_provider_subscription(
        &self,
        id: Uuid,
        at_period_end: bool,
    ) -> Result<ProviderSubscription, PaymentsError> {
        self.call(
            Method::POST,
            &mirror_path(id, Some("cancel")),
            Some(&CancelBody { at_period_end }),
        )
        .await
    }

    async fn resume_provider_subscription(
        &self,
        id: Uuid,
    ) -> Result<ProviderSubscription, PaymentsError> {
        self.call(
            Method::POST,
            &mirror_path(id, Some("resume")),
            Some(&EmptyBody {}),
        )
        .await
    }

    async fn change_provider_price(
        &self,
        id: Uuid,
        price_ref: &str,
        proration: Proration,
    ) -> Result<ProviderSubscription, PaymentsError> {
        self.call(
            Method::POST,
            &mirror_path(id, Some("change-price")),
            Some(&ChangePriceBody {
                price_ref,
                proration,
            }),
        )
        .await
    }

    async fn schedule_provider_price(
        &self,
        id: Uuid,
        price_ref: &str,
    ) -> Result<ProviderSubscription, PaymentsError> {
        self.call(
            Method::POST,
            &mirror_path(id, Some("schedule-price")),
            Some(&PriceBody { price_ref }),
        )
        .await
    }

    async fn charge_provider_extra_units(
        &self,
        id: Uuid,
        units: u32,
        idempotency_key: &str,
    ) -> Result<ExtraUnitCharge, PaymentsError> {
        self.call(
            Method::POST,
            &mirror_path(id, Some("extra-unit-charge")),
            Some(&ExtraUnitsBody {
                units,
                idempotency_key,
            }),
        )
        .await
    }

    async fn set_provider_subscription_quantity(
        &self,
        id: Uuid,
        quantity: u32,
    ) -> Result<ProviderSubscription, PaymentsError> {
        self.call(
            Method::POST,
            &mirror_path(id, Some("quantity")),
            Some(&QuantityBody { quantity }),
        )
        .await
    }

    async fn provider_portal(
        &self,
        id: Uuid,
        return_url: &str,
    ) -> Result<PortalSession, PaymentsError> {
        self.call(
            Method::POST,
            &mirror_path(id, Some("portal")),
            Some(&PortalBody { return_url }),
        )
        .await
    }

    async fn add_item(&self, id: Uuid, price_ref: &str) -> Result<AddedItem, PaymentsError> {
        self.call(
            Method::POST,
            &mirror_path(id, Some("items")),
            Some(&ItemBody { price_ref }),
        )
        .await
    }

    async fn report_usage(
        &self,
        id: Uuid,
        events: &[UsageEvent],
    ) -> Result<UsageReport, PaymentsError> {
        self.call(
            Method::POST,
            &mirror_path(id, Some("usage")),
            Some(&UsageBody { events }),
        )
        .await
    }

    async fn provider_prices(&self) -> Result<Vec<ProviderPrice>, PaymentsError> {
        self.call::<(), _>(Method::GET, "/v1/provider-catalog/prices", None)
            .await
    }

    async fn adopt_provider_subscription(
        &self,
        request: &AdoptProviderSubscription,
    ) -> Result<ProviderSubscription, PaymentsError> {
        self.call(
            Method::POST,
            "/v1/provider-subscriptions/adopt",
            Some(request),
        )
        .await
    }
}
