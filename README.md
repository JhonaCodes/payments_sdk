# payments_sdk

Client of the Payments router for a product's Rust backend:

- signed requests (`X-Payments-*`, HMAC-SHA256);
- verification of the notices the router posts to your `notify_url`;
- the types of the contract.

The router decides nothing about your product. It only sends the customer to the provider's checkout (Stripe, ePayco) and tells you what happened. The full contract is the router's `llms.txt` (`https://<router>/llms.txt`).

```toml
payments_sdk = { git = "https://github.com/JhonaCodes/payments_sdk", tag = "v0.8.0" }
```

## Integrate a product in five steps

1. **Merchant.** In the router's panel, create your merchant with:
   - `slug`;
   - `notify_url` (your notice route, below);
   - `return_url_prefixes` (one per site the customer may come back to, router 0.11+);
   - an `hmac_secret` of at least 16 characters.

   Connect its provider accounts and payment methods there.

2. **Configuration.** Set three variables, all or none:
   - `PAYMENTS_BASE_URL`
   - `PAYMENTS_MERCHANT_SLUG`
   - `PAYMENTS_HMAC_SECRET`

   Build the client once:

   ```rust
   use payments_sdk::{PaymentsClient, PaymentsConfig, PaymentsGateway};

   let client = PaymentsClient::new(PaymentsConfig::new(&base_url, &slug, &secret))?;
   // Depend on `Arc<dyn PaymentsGateway>` so tests can inject a fake.
   ```

3. **Charge.** Ask for a checkout and send the customer to `checkout_url`:

   ```rust
   use payments_sdk::CreateIntent;

   // A subscription the provider bills with your own plan (Stripe Price):
   let intent = client.create_intent(&CreateIntent {
       external_order_id: format!("{company}:{plan}:{now}"),
       external_product_ref: plan.into(),
       external_user_ref: company.to_string(),
       provider: Some("stripe".into()),
       provider_plan: Some(stripe_price_id.into()),
       return_url: Some(format!("{app}/plans?billing=return")),
       ..CreateIntent::default()
   }).await?;
   ```

   A subscription the router charges itself (ePayco) is `client.create_subscription(...)`, and the customer goes to its `subscribe_url`.

4. **Notices.** Your route (public: the signature is the credential) verifies the raw body, records the notice once per `event_id`, and re-reads the intent before acting:

   ```rust
   use payments_sdk::{verify_notice, NoticeEnvelope, SignedHeaders};

   let headers = SignedHeaders::read(|name| header(name));
   verify_notice(&headers, &raw_body, "/v1/payments/notice", &slug, &secret, Utc::now())
       .map_err(|_| unauthorized())?;                 // 401: refused for good
   let envelope: NoticeEnvelope = serde_json::from_slice(&raw_body)?;
   // insert by envelope.event_id; if already processed → 200 and stop
   let intent = client.get_intent(notice.intent_id).await?;  // the truth
   ```

5. **Answer.** Your answer drives the router's retries:

   | You answer | The router |
   | --- | --- |
   | `2xx` | delivered; also answer it for a duplicate you already processed |
   | `408`, `429`, `5xx`, no answer | retries after 1 min, 5 min, 30 min, 2 h and 12 h |
   | any other `4xx` | your refusal; never retried |

   Answer `503` while your configuration or database is not ready, and a `4xx` only for a notice you will never accept.

## Unit pricing (router subscriptions)

A router plan may carry `unit_amount` and `included_units` (router 0.10+). Every period then charges `amount + unit_amount × max(0, units − included_units)`, in minor units. The subscription carries the `units` you report:

```rust
use payments_sdk::{CreateSubscription, PaymentsGateway};

// Open it with the units it counts from the first charge…
let subscription = client.create_subscription(&CreateSubscription {
    external_plan_ref: "corporativo".into(),
    external_user_ref: company.to_string(),
    units: Some(active_workers),
    ..CreateSubscription::default()
}).await?;

// …and report every change. It applies from the next charge (never
// mid-period); the same units again change nothing, so retrying is safe.
let updated = client.update_subscription_units(subscription.subscription_id, active_workers).await?;
// `updated.amount` is what the next period charges.
```

- `units` is refused (`422`) on a plan without `unit_amount`, and on a cancelled subscription (`409`).
- `Plan::period_amount(units)` and `period_amount(...)` compute the charge exactly as the router does, to show the next charge before asking the router.
- `Subscription` adds `base_amount`, `unit_amount`, `included_units` and `units`; `amount` is the next period's charge. A `subscription_charge` notice's top-level `amount` is what that charge took.

## Managing a router subscription

| Method | Router route | What it does |
| --- | --- | --- |
| `change_subscription_plan(id, external_plan_ref)` | `POST /v1/subscriptions/{id}/plan` | Another active plan in the same currency, from the next charge; keeps `units`. `409` cancelled or `charge_in_progress` (retry later), `422` unusable plan |
| `resume_subscription(id)` | `POST /v1/subscriptions/{id}/resume` | A cancelled subscription whose paid period has not ended and that keeps its card is active again; next charge at `current_period_end`. Else `409` with details starting `not_resumable` |
| `cancel_subscription(id, immediate)` | `POST /v1/subscriptions/{id}/cancel` | `false`: paid until `current_period_end`. `true`: the paid period ends now (also on one already cancelled) |
| `subscriptions_of(external_user_ref)` | `GET /v1/subscriptions/by-user/{ref}` | Every subscription of that customer, newest first, with its `subscribe_url`/`manage_url`: recovers an activation whose notice was lost |

| `schedule_subscription_plan(id, external_plan_ref)` | `POST /v1/subscriptions/{id}/plan` with `"at": "period_end"` | The change waits for the next charge: plan, price and billing day stay until then, nothing is charged now; `upcoming_plan_ref`/`upcoming_from` show it. The current plan withdraws it |
| `cancel_subscription_for_customer(id, immediate)` | `POST /v1/subscriptions/{id}/cancel` with `"on_behalf_of": "customer"` | The customer asked the merchant: `cancel_reason` `customer_request`, resumable while the paid period lasts |
| `charge_extra_units(id, units, idempotency_key)` | `POST /v1/subscriptions/{id}/extra-unit-charge` | Charges now, once, `units` × `unit_amount` with the card; the period and the units do not change. Same key, same answer, no second charge |

Since 0.8.0 `PaymentsGateway` also requires `cancel_intent` (router 0.14+): it withdraws a checkout nobody paid, so a merchant keeps one live checkout per customer (`409` when it was paid or is being paid). Since 0.6.0 `cancel_subscription` takes `immediate`; the four methods are required by `PaymentsGateway` (a fake implements them). Since 0.7.0 so are `schedule_subscription_plan`, `cancel_subscription_for_customer` and `charge_extra_units`, and `ProviderSubscriptions` requires `schedule_provider_price` and `charge_provider_extra_units`.

## Scheduled changes and one-off extra units at the provider

| Method | Router route | What it does |
| --- | --- | --- |
| `schedule_provider_price(id, price_ref)` | `POST /v1/provider-subscriptions/{id}/schedule-price` | Another price (interval or plan) from the end of the paid period, with a provider schedule: nothing charged now, no proration. `upcoming_price_ref`/`upcoming_from` show it; the current price withdraws it |
| `charge_provider_extra_units(id, units, idempotency_key)` | `POST /v1/provider-subscriptions/{id}/extra-unit-charge` | An invoice of one line charged now to the subscription's card, priced as the next `units` at the current quantity; the cycle, the quantity and the next invoice do not change. Ask it before raising the quantity |

`ExtraUnitCharge.status` is `paid`, `rejected` (with the provider's `message`) or `pending`. On ePayco a pending one is settled later and announced as a `payment` notice whose `external_order_id` is `extra-units:{subscription_id}:{idempotency_key}`. On Stripe nothing settles it by itself: send the same request again (same key, after a few minutes) and the router answers the invoice's outcome, charging at most once.

The customer portal (`provider_portal`) only replaces the card and shows the invoices since router 0.13: cancelling, changing the plan or the quantity go through these methods.

## Notice types

| `type` | Read it as | Act on |
| --- | --- | --- |
| `payment` | `PaymentNotice` | `status` after re-reading the intent; with `provider_plan`, `provider_transaction_id` is the provider's subscription (`sub_…`) |
| `subscription_charge` | `PaymentNotice` (with `subscription`) | a router subscription's charge; access until `current_period_end` |
| `subscription_charge_upcoming` | `SubscriptionEventNotice` | tell the customer the amount and the date |
| `subscription_cancelled` | `SubscriptionEventNotice` | no more charges; access until `current_period_end` |
| `subscription_setup_expired` | `SubscriptionEventNotice` (`external_plan_ref`) | the card setup link expired with no card: the subscription is cancelled, drop the pending one |
| `subscription_updated` | `SubscriptionEventNotice` (`external_plan_ref`, `reason`: `plan_changed`, `plan_change_scheduled`, `plan_change_withdrawn`, `resumed`) | the plan changed or it was resumed: apply `subscription` |
| `provider_subscription` | `ProviderSubscriptionNotice` | a subscription the provider manages changed (`reason`: `activated`, `renewed`, `payment_failed`, `cancel_scheduled`, `resumed`, `ended`, `updated`, `suspended`); apply its `subscription` snapshot unless its `version` is at or below the one you applied. `suspended` (router 0.14+): one of its charges was disputed or refunded in full at the provider; stop the service and cancel it, whatever its version |
| `subscription_suspended` | `SubscriptionEventNotice` (`reason`: `payment_reversed`) | router 0.14+: a paid charge of a router subscription was reversed by ePayco (state 6); stop the service and cancel the subscription |
| `subscription_charge_held` | `SubscriptionEventNotice` (`reason`: `payment_held`) | router 0.14+: ePayco holds the money of a paid charge for review (state 7); record it, nothing moved back yet |

Since 0.8.0 `Subscription` and `ProviderSubscription` carry `suspended_at`: the reconciliation sees a suspension even when its notice was lost.

Record a type you do not know and answer `2xx`; never refuse it. `NoticeType` is `#[non_exhaustive]`: match it with a fallback arm.

## Subscriptions the provider manages

A charge with `provider_plan` opens a subscription the provider bills with the merchant's own plan (a Stripe Price). The router keeps its **mirror** (`ProviderSubscription`: the state as the provider reports it, with a growing `version`) and passes every operation on to the provider, so the product never holds the provider's keys nor its webhooks. Use the `ProviderSubscriptions` trait (implemented by `PaymentsClient`):

| Method | Router route | What the provider does |
| --- | --- | --- |
| `provider_subscription(id)` | `GET /v1/provider-subscriptions/{id}` | — (the mirror) |
| `provider_subscriptions_of(external_user_ref)` | `GET /v1/provider-subscriptions/by-user/{ref}` | — (live ones first) |
| `cancel_provider_subscription(id, at_period_end)` | `POST …/{id}/cancel` | ends it now or at the period end |
| `resume_provider_subscription(id)` | `POST …/{id}/resume` | undoes a scheduled end |
| `change_provider_price(id, price_ref, proration)` | `POST …/{id}/change-price` | moves the base item to another price |
| `set_provider_subscription_quantity(id, quantity)` | `POST …/{id}/quantity` | sets the units of the base item (1 to 100,000), no proration: from the next period; the same quantity never reaches the provider |
| `provider_portal(id, return_url)` | `POST …/{id}/portal` | a page where the customer manages it (the URL signs them in: never store or log it) |
| `add_item(id, price_ref)` | `POST …/{id}/items` | adds a metered item (idempotent by price) |
| `report_usage(id, events)` | `POST …/{id}/usage` | bills metered usage; `identifier` makes a repeat count once |
| `provider_prices()` | `GET /v1/provider-catalog/prices` | the merchant's prices at the provider, with the `tiers` of each graduated price |
| `adopt_provider_subscription(request)` | `POST /v1/provider-subscriptions/adopt` | — (mirrors a subscription opened before the router; below) |

Every change comes back as a `provider_subscription` notice as well, so a product can act on the notice alone.

### Several units of a plan (router 0.11+)

A family pays one subscription for all its children: open it with `quantity` and change it as children join or leave.

```rust
let intent = client.create_intent(&CreateIntent {
    external_order_id: format!("family-{parent_id}-{period}"),
    external_product_ref: "familia_mensual".into(),
    external_user_ref: parent_id.to_string(),
    provider: Some("stripe".into()),
    provider_plan: Some(price_ref.clone()),
    quantity: Some(children),            // 1 to 100,000; None = one unit
    return_url: Some("https://familiar.aulamas.com/billing".into()),
    ..CreateIntent::default()
}).await?;

// Later, a sibling joins: applies from the next period, no proration.
let mirror = client.set_provider_subscription_quantity(mirror_id, children + 1).await?;
```

- The intent's `amount` is what the provider bills for that many units: the plan's amount times `quantity`, or, on a **graduated** price, each unit at its tier's price (tier 1 = the first child, the next tier = each sibling).
- `ProviderPrice::tiers` lists a graduated price's tiers (`up_to`, `unit_amount_minor`); it is empty for a price with one amount per unit.
- `ProviderSubscription::quantity` and `Intent::quantity` carry the units.

### Adopt a subscription opened before the router

A subscription the product opened at the provider directly (before it moved to the router) has no mirror, so none of the operations above can reach it. `adopt_provider_subscription` registers its mirror (`POST /v1/provider-subscriptions/adopt`); the router reads it from the merchant's own provider account and writes nothing to the provider:

```rust
use payments_sdk::{AdoptProviderSubscription, ProviderSubscriptions};

let mirror = client.adopt_provider_subscription(&AdoptProviderSubscription {
    provider: "stripe".into(),
    provider_subscription_id: stored_sub_id.clone(),   // the `sub_…` you kept
    external_user_ref: company.to_string(),
    external_order_id: stored_sub_id.clone(),
    external_product_ref: plan.into(),
}).await?;
// Apply `mirror` as you apply a notice's snapshot: live → active plan,
// ended (`status.has_ended()`) → back to your free plan.
```

- The answer is the mirror (`origin_intent_id: null`); **no notice** is sent for the adoption itself. Later changes (renewals, failed charges, the end) arrive as `provider_subscription` notices.
- Adopting again with the same `external_user_ref` answers the same mirror (idempotent); with another one, `409`.
- `404` when the subscription is not on the merchant's provider account, or its metadata names another merchant.
- An ended subscription is adopted too, so the product can take the plan down.
- Only adopt the `sub_…` you stored for that same customer: the router cannot verify `external_user_ref`.

## Errors

`PaymentsError::Rejected { status, error_code, details }` keeps the router's error body. `is_retryable()` tells a transient failure (no answer, `408`, `429`, `5xx`) from a definitive one.
