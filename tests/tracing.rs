use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use i10_laravel::I10ServiceProvider;
use laravel::Application;
use laravel::http::client;
use laravel::mail::{self, Message};
use opentelemetry::Value;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::trace::{
    BatchConfigBuilder, BatchSpanProcessor, SdkTracerProvider, SpanData, SpanExporter,
};
use serde_json::json;

#[derive(Debug, Clone, Default)]
struct Exported(Arc<Mutex<Vec<SpanData>>>);

impl SpanExporter for Exported {
    async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
        self.0.lock().unwrap().extend(batch);
        Ok(())
    }
}

#[tokio::test]
async fn tracing_records_i10_provider_message_id() {
    let exported = Exported::default();
    let batch = BatchConfigBuilder::default()
        .with_scheduled_delay(Duration::from_secs(3600))
        .build();
    let provider = SdkTracerProvider::builder()
        .with_span_processor(
            BatchSpanProcessor::builder(exported.clone())
                .with_batch_config(batch)
                .build(),
        )
        .build();

    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_providers(|providers| {
            providers.add(I10ServiceProvider);
        })
        .with_envs([
            ("MAIL_MAILER", "i10"),
            ("I10_API_KEY", "i10_trace_key"),
            ("LOG_LEVEL", "warn"),
        ])
        .with_logging(move |logging, _| {
            logging.tracer_provider(provider);
        })
        .create();
    let logs = app.init_logging().expect("logger installs");

    app.scope(async || {
        let _http = client::fake().with(
            "api.i10.tech/emails",
            client::response().json(json!({ "id": "msg_trace_123" })),
        );

        let sent = mail::to("ada@acme.test")
            .send(Message::new().subject("Traced").text("Hi"))
            .await
            .unwrap();
        assert_eq!(sent.id(), Some("msg_trace_123"));
    })
    .await;

    drop(logs);

    let spans = exported.0.lock().unwrap();
    let send = spans
        .iter()
        .find(|span| span.name == "mail.send")
        .expect("mail.send span recorded");
    let attrs: HashMap<&str, Value> = send
        .attributes
        .iter()
        .map(|kv| (kv.key.as_str(), kv.value.clone()))
        .collect();

    assert_eq!(attrs.get("mail.mailer"), Some(&Value::from("i10")));
    assert_eq!(attrs.get("mail.transport"), Some(&Value::from("i10")));
    assert_eq!(
        attrs.get("mail.provider.message_id"),
        Some(&Value::from("msg_trace_123"))
    );
}
