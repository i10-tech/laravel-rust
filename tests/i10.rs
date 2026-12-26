use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use i10_laravel::{I10Config, I10ServiceProvider, Template, Topic};
use laravel::Application;
use laravel::config::Env;
use laravel::config::mail::MailerConfig;
use laravel::config::queue::{ConnectionConfig, FailedJobs};
use laravel::crypt::{Cipher, Encrypter};
use laravel::foundation::ApplicationBuilder;
use laravel::http::client::{self, Request};
use laravel::mail::{self, Attachment, Mailable, Message};
use laravel::queue::{Driver, Reservation, ReservedJob};
use laravel::testing::MakesConsoleRequests;
use serde_json::{Value, json};

struct OrderShipped {
    order_id: u64,
}

impl Mailable for OrderShipped {
    fn build(&self) -> laravel::Result<Message> {
        Ok(Message::new()
            .subject(format!("Order #{} has shipped", self.order_id))
            .html(format!("<p>Order #{} is on its way.</p>", self.order_id))
            .text(format!("Order #{} has shipped.", self.order_id)))
    }
}

struct Welcome;

impl Mailable for Welcome {
    fn build(&self) -> laravel::Result<Message> {
        Ok(Message::new()
            .to("admin@example.com")
            .subject("Welcome")
            .text("Hi"))
    }
}

fn configure() -> ApplicationBuilder {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_providers(|providers| {
            providers.add(I10ServiceProvider);
        })
        .with_envs([
            ("APP_NAME", "Acme"),
            ("MAIL_MAILER", "i10"),
            ("MAIL_FROM_ADDRESS", "orders@acme.test"),
            ("I10_API_KEY", "i10_test"),
        ])
        .with_config(|config, _| {
            config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
        })
}

fn i10_accepts(id: &'static str) -> client::FakeResponse {
    client::response().json(json!({ "id": id }))
}

fn i10_body(request: &Request) -> Value {
    request.json().unwrap()
}

#[derive(Clone, Default)]
struct MemoryQueue {
    jobs: Arc<Mutex<VecDeque<String>>>,
    released: Arc<Mutex<usize>>,
    deleted: Arc<Mutex<usize>>,
}

struct MemoryJob {
    payload: String,
    released: Arc<Mutex<usize>>,
    deleted: Arc<Mutex<usize>>,
}

impl Driver for MemoryQueue {
    type Job = MemoryJob;

    async fn push(&self, _queue: &str, payload: String, _delay: Duration) -> laravel::Result<()> {
        self.jobs.lock().unwrap().push_back(payload);
        Ok(())
    }

    async fn reserve(&self, _queues: &[String]) -> laravel::Result<Option<MemoryJob>> {
        Ok(self
            .jobs
            .lock()
            .unwrap()
            .pop_front()
            .map(|payload| MemoryJob {
                payload,
                released: Arc::clone(&self.released),
                deleted: Arc::clone(&self.deleted),
            }))
    }

    async fn clear(&self, _queue: &str) -> laravel::Result<u64> {
        let mut jobs = self.jobs.lock().unwrap();
        let count = jobs.len() as u64;
        jobs.clear();
        Ok(count)
    }
}

impl ReservedJob for MemoryJob {
    fn queue(&self) -> &str {
        "default"
    }

    fn payload(&self) -> &str {
        &self.payload
    }

    fn attempts(&self) -> u32 {
        1
    }

    async fn renew(&self) -> laravel::Result<Reservation> {
        Ok(Reservation::Held)
    }

    async fn delete(&self) -> laravel::Result<Reservation> {
        *self.deleted.lock().unwrap() += 1;
        Ok(Reservation::Held)
    }

    async fn release(&self, _delay: Duration) -> laravel::Result<Reservation> {
        *self.released.lock().unwrap() += 1;
        Ok(Reservation::Held)
    }
}

#[tokio::test]
async fn i10_receives_every_field_with_the_email_id_as_its_idempotency_key() {
    let app = configure().create();
    app.scope(async || {
        let disk = laravel::storage::fake("local").unwrap();
        disk.put("invoices/42.pdf", "pdf bytes").await.unwrap();
        let http = client::fake().with("api.i10.tech/emails", i10_accepts("msg_1"));

        let sent = mail::to(("taylor@laravel.com", "Taylor Otwell"))
            .cc("sales@acme.test")
            .bcc("audit@acme.test")
            .send(
                Message::new()
                    .from(("billing@acme.test", "Acme Billing"))
                    .reply_to(["help@acme.test", "billing@acme.test"])
                    .subject("Your invoice")
                    .html(r#"<img src="cid:logo"> Thanks!"#)
                    .text("Thanks!")
                    .header("List-Unsubscribe", "<https://acme.test/unsubscribe>")
                    .tag("category", "invoice")
                    .attach(
                        Attachment::from_storage_disk("local", "invoices/42.pdf")
                            .name("Invoice.pdf"),
                    )
                    .attach(Attachment::from_url("https://cdn.acme.test/terms.pdf"))
                    .embed("logo", Attachment::from_bytes("logo bytes", "logo.png")),
            )
            .await
            .unwrap();

        assert_eq!(sent.id(), Some("msg_1"));
        let request = &http.sent()[0];
        assert_eq!(request.header("authorization"), Some("Bearer i10_test"));
        assert_eq!(request.header("user-agent"), Some("i10-laravel-rust/0.1.0"));
        let key = request.header("idempotency-key").unwrap();
        assert_eq!(key.len(), 36);
        assert_eq!(
            i10_body(request),
            json!({
                "from": "Acme Billing <billing@acme.test>",
                "to": ["Taylor Otwell <taylor@laravel.com>"],
                "cc": ["sales@acme.test"],
                "bcc": ["audit@acme.test"],
                "reply_to": ["help@acme.test", "billing@acme.test"],
                "subject": "Your invoice",
                "html": "<img src=\"cid:logo\"> Thanks!",
                "text": "Thanks!",
                "headers": { "List-Unsubscribe": "<https://acme.test/unsubscribe>" },
                "tags": [{ "name": "category", "value": "invoice" }],
                "attachments": [
                    {
                        "filename": "Invoice.pdf",
                        "content_type": "application/pdf",
                        "content": STANDARD.encode("pdf bytes"),
                    },
                    {
                        "filename": "terms.pdf",
                        "content_type": "application/pdf",
                        "path": "https://cdn.acme.test/terms.pdf",
                    },
                    {
                        "filename": "logo.png",
                        "content_type": "image/png",
                        "content": STANDARD.encode("logo bytes"),
                        "content_id": "logo",
                    },
                ],
            })
        );
    })
    .await;
}

#[tokio::test]
async fn i10_templates_and_topics_are_typed_options_other_transports_ignore() {
    let app = configure().create();
    app.scope(async || {
        let http = client::fake().with("api.i10.tech/emails", i10_accepts("msg_2"));
        let template = || {
            Message::new()
                .subject("Welcome")
                .with(
                    Template::new("welcome")
                        .variable("CTA_LINK", "https://acme.test")
                        .variable("SEATS", 3),
                )
                .with(Topic::new("onboarding"))
        };

        mail::to("taylor@laravel.com")
            .send(template())
            .await
            .unwrap();
        mail::mailer("log")
            .to("taylor@laravel.com")
            .send(template())
            .await
            .unwrap();
        let error = mail::to("taylor@laravel.com")
            .send(template().html("<p>Hi</p>"))
            .await
            .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("an i10 template supplies the email's body")
        );
        http.assert_sent_count(1);
        let body = i10_body(&http.sent()[0]);
        assert_eq!(
            body["template"],
            json!({ "id": "welcome", "variables": { "CTA_LINK": "https://acme.test", "SEATS": 3 } })
        );
        assert_eq!(body["topic_id"], "onboarding");
        for absent in [
            "html",
            "text",
            "headers",
            "cc",
            "bcc",
            "reply_to",
            "tags",
            "attachments",
        ] {
            assert!(
                body.get(absent).is_none(),
                "empty field {absent} was sent: {body}"
            );
        }
    })
    .await;
}

#[tokio::test]
async fn i10_rejections_report_the_providers_message() {
    let app = configure().create();
    app.scope(async || {
        let _http = client::fake().with(
            "api.i10.tech/emails",
            client::response()
                .status(422)
                .json(json!({ "statusCode": 422, "name": "validation_error", "message": "Invalid `from` field." })),
        );

        let error = mail::to("taylor@laravel.com")
            .send(Message::new().text("Hi"))
            .await
            .unwrap_err();

        assert_eq!(error.status(), 500);
        assert!(
            error
                .to_string()
                .contains("i10 rejected the email with HTTP 422: Invalid `from` field."),
            "{error}"
        );

        let _http = client::fake().with(
            "api.i10.tech/emails",
            client::response().status(503).body("upstream unavailable"),
        );
        let outage = mail::to("taylor@laravel.com")
            .send(Message::new().text("Hi"))
            .await
            .unwrap_err();
        assert!(
            outage
                .to_string()
                .contains("i10 rejected the email with HTTP 503: upstream unavailable"),
            "{outage}"
        );
    })
    .await;
}

#[tokio::test]
async fn a_missing_i10_key_fails_the_send_not_the_startup() {
    let app = configure().with_envs([("I10_API_KEY", "")]).create();
    app.scope(async || {
        let http = client::fake();

        let error = mail::to("taylor@laravel.com")
            .send(Message::new().text("Hi"))
            .await
            .unwrap_err();

        assert!(error.to_string().contains("set `I10_API_KEY`"), "{error}");
        http.assert_sent_count(0);
    })
    .await;
}

#[tokio::test]
async fn queued_email_is_rendered_by_the_sender_and_delivered_by_the_worker() {
    let app = configure()
        .with_config(|config, _| {
            config.mail.queue_connection = Some("sync".into());
        })
        .create();
    app.scope(async || {
        let http = client::fake().with("api.i10.tech/emails", i10_accepts("msg_queued"));

        mail::to("taylor@laravel.com")
            .queue(OrderShipped { order_id: 7 })
            .await
            .unwrap();
        mail::to("taylor@laravel.com")
            .queue(
                Message::new()
                    .subject("Welcome")
                    .with(Template::new("welcome").variable("NAME", "Taylor"))
                    .with(Topic::new("onboarding"))
                    .attach(Attachment::from_bytes(vec![0, 159, 146, 150], "data.bin")),
            )
            .await
            .unwrap();

        let body = i10_body(&http.sent()[0]);
        assert_eq!(body["subject"], "Order #7 has shipped");
        assert_eq!(body["html"], "<p>Order #7 is on its way.</p>");
        let second = i10_body(&http.sent()[1]);
        assert_eq!(
            second["template"],
            json!({ "id": "welcome", "variables": { "NAME": "Taylor" } })
        );
        assert_eq!(second["topic_id"], "onboarding");
        assert_eq!(second["attachments"][0]["filename"], "data.bin");
        assert_eq!(
            second["attachments"][0]["content"],
            STANDARD.encode([0, 159, 146, 150])
        );
    })
    .await;
}

#[tokio::test]
async fn background_email_and_mail_fake_work() {
    let app = configure().create();
    app.scope(async || {
        let http = client::fake().with("api.i10.tech/emails", i10_accepts("msg_bg"));

        mail::to("taylor@laravel.com")
            .send_background(OrderShipped { order_id: 9 })
            .unwrap();

        tokio::time::timeout(Duration::from_secs(5), async {
            while http.sent().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("background send reaches i10");
        assert_eq!(i10_body(&http.sent()[0])["subject"], "Order #9 has shipped");

        let mail = mail::fake();
        mail::send_background(Welcome).unwrap();
        mail.assert_sent::<Welcome>();
    })
    .await;
}

#[tokio::test]
async fn attachments_over_25_mib_fail_the_send() {
    let app = configure().create();
    app.scope(async || {
        let disk = laravel::storage::fake("local").unwrap();
        disk.put("big.bin", vec![0_u8; 20 * 1024 * 1024])
            .await
            .unwrap();
        let http = client::fake();

        let error = mail::to("taylor@laravel.com")
            .send(
                Message::new()
                    .attach(Attachment::from_bytes(
                        vec![0_u8; 10 * 1024 * 1024],
                        "a.bin",
                    ))
                    .attach(Attachment::from_storage("big.bin")),
            )
            .await
            .unwrap_err();

        assert!(error.to_string().contains("over 25 MiB"), "{error}");
        http.assert_sent_count(0);
    })
    .await;
}

#[tokio::test]
async fn application_sends_through_mail_mailer_i10_to_local_server() {
    #[derive(Default)]
    struct Captured {
        path: String,
        headers: HeaderMap,
        body: Value,
    }

    let captured = Arc::new(Mutex::new(Captured::default()));
    let state = Arc::clone(&captured);
    let router = Router::new().route(
        "/emails",
        post(move |headers: HeaderMap, body: Bytes| {
            let state = Arc::clone(&state);
            async move {
                let parsed: Value = serde_json::from_slice(&body).expect("valid json");
                let mut guard = state.lock().unwrap();
                guard.path = "/emails".to_owned();
                guard.headers = headers;
                guard.body = parsed;
                (StatusCode::OK, axum::Json(json!({ "id": "msg_local_1" })))
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_providers(|providers| {
            providers.add(I10ServiceProvider);
        })
        .with_envs([
            ("APP_NAME", "Acme"),
            ("MAIL_MAILER", "i10"),
            ("MAIL_FROM_ADDRESS", "orders@acme.test"),
            ("I10_API_KEY", "i10_local_key"),
            ("I10_BASE_URL", base_url.as_str()),
        ])
        .create();

    let sent = app
        .scope(async || {
            mail::to(("ada@acme.test", "Ada"))
                .bcc("audit@acme.test")
                .send(
                    Message::new()
                        .subject("Order shipped")
                        .html(r#"<p>Shipped <img src="cid:logo"></p>"#)
                        .text("Shipped")
                        .header("X-Order", "42")
                        .tag("category", "shipping")
                        .attach(Attachment::from_bytes("PDF", "receipt.pdf"))
                        .embed("logo", Attachment::from_bytes("PNG", "logo.png"))
                        .with(Topic::new("order-updates")),
                )
                .await
                .unwrap()
        })
        .await;

    server.abort();

    assert_eq!(sent.id(), Some("msg_local_1"));
    let got = captured.lock().unwrap();
    assert_eq!(got.path, "/emails");
    assert_eq!(
        got.headers
            .get("authorization")
            .and_then(|v| v.to_str().ok()),
        Some("Bearer i10_local_key")
    );
    assert_eq!(
        got.headers.get("user-agent").and_then(|v| v.to_str().ok()),
        Some("i10-laravel-rust/0.1.0")
    );
    assert_eq!(
        got.headers
            .get("idempotency-key")
            .and_then(|v| v.to_str().ok())
            .map(str::len),
        Some(36)
    );
    assert_eq!(
        got.body,
        json!({
            "from": "Acme <orders@acme.test>",
            "to": ["Ada <ada@acme.test>"],
            "bcc": ["audit@acme.test"],
            "subject": "Order shipped",
            "html": "<p>Shipped <img src=\"cid:logo\"></p>",
            "text": "Shipped",
            "headers": { "X-Order": "42" },
            "tags": [{ "name": "category", "value": "shipping" }],
            "topic_id": "order-updates",
            "attachments": [
                {
                    "filename": "receipt.pdf",
                    "content_type": "application/pdf",
                    "content": STANDARD.encode("PDF"),
                },
                {
                    "filename": "logo.png",
                    "content_type": "image/png",
                    "content": STANDARD.encode("PNG"),
                    "content_id": "logo",
                },
            ],
        })
    );
}

#[tokio::test]
async fn failover_from_i10_tries_backup_on_outage() {
    let app = configure()
        .with_config(|config, _| {
            config.mail.add_mailer(
                "backup",
                I10Config::new("i10_backup").endpoint("https://backup.acme.test"),
            );
            config
                .mail
                .add_mailer("resilient", MailerConfig::failover(["i10", "backup"]));
            config.mail.default = "resilient".into();
        })
        .create();

    app.scope(async || {
        let http = client::fake()
            .with("api.i10.tech/*", 503)
            .with("backup.acme.test/*", i10_accepts("msg_backup_1"));

        let sent = mail::to("taylor@laravel.com")
            .send(Message::new().text("Hi"))
            .await
            .unwrap();

        assert_eq!(sent.id(), Some("msg_backup_1"));
        let keys: Vec<_> = http
            .sent()
            .iter()
            .map(|request| request.header("idempotency-key").unwrap().to_owned())
            .collect();
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0], keys[1]);
    })
    .await;
}

#[tokio::test]
async fn queued_worker_stops_on_refusal_and_retries_on_outage() {
    for (status, want_released, want_deleted) in
        [(422, 0, 1), (403, 0, 1), (429, 1, 0), (503, 1, 0)]
    {
        let queue = MemoryQueue::default();
        let queue_for_driver = queue.clone();
        let app = configure()
            .with_config(|config, _| {
                config.queue.add_connection(
                    "memory",
                    ConnectionConfig::custom("memory").queue("default"),
                );
                config.queue.default = "memory".to_owned();
                config.queue.failed = FailedJobs::Discard;
                config.mail.queue_connection = Some("memory".into());
            })
            .with_services(move |app| {
                let jobs = queue_for_driver;
                app.queue().extend("memory", move |_, _| {
                    let jobs = jobs.clone();
                    async move { Ok(jobs) }
                });
            })
            .create();

        app.scope(async || {
            let _http = client::fake().with(
                "api.i10.tech/emails",
                client::response()
                    .status(status)
                    .json(json!({ "message": "provider response" })),
            );

            mail::to("taylor@laravel.com")
                .queue(Message::new().text("Hi"))
                .await
                .unwrap();

            app.command("queue:work --stop-when-empty").await;
        })
        .await;

        assert_eq!(
            *queue.released.lock().unwrap(),
            want_released,
            "HTTP {status} released count"
        );
        assert_eq!(
            *queue.deleted.lock().unwrap(),
            want_deleted,
            "HTTP {status} deleted count"
        );
    }
}

#[test]
fn config_from_env_reads_variables_and_redacts_key_in_debug() {
    let env = Env::from_iter([
        ("I10_API_KEY", "i10_secret_123"),
        ("I10_BASE_URL", "https://sandbox.i10.tech"),
    ]);
    let config = I10Config::from_env(&env);

    assert_eq!(config.key, "i10_secret_123");
    assert_eq!(config.endpoint, "https://sandbox.i10.tech");
    assert!(!format!("{config:?}").contains("i10_secret_123"));
}
