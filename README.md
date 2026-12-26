# i10 for Laravel for Rust

[i10](https://docs.i10.tech) mail transport and service provider for [Laravel for Rust](https://laravel.com/rust). Requires Rust 1.99 or later and `laravel-rust` 0.5.0.

## Install

```bash
cargo add i10-laravel
```

Register `I10ServiceProvider` in `src/app.rs`:

```rust
use i10_laravel::I10ServiceProvider;
use laravel::Application;

Application::configure()
    .with_providers(|providers| {
        providers.add(I10ServiceProvider);
    });
```

## Setup

Set `MAIL_MAILER` and `I10_API_KEY` in `.env`:

```ini
MAIL_MAILER=i10
I10_API_KEY=i10_live_123456789
```

You can point the transport at another base URL with `I10_BASE_URL` (default `https://api.i10.tech`), or define additional i10 mailers in `src/config/mail.rs` with `I10Config::new(...)`.

## Sending a mailable

Define a `Mailable` as usual and send or queue it with `laravel::mail`:

```rust
use laravel::mail::{self, Mailable, Message};
use laravel::view::{data, view};

pub struct OrderShipped {
    pub order_id: u64,
}

impl Mailable for OrderShipped {
    fn build(&self) -> laravel::Result<Message> {
        Ok(Message::new()
            .subject(format!("Order #{} has shipped", self.order_id))
            .view(view("mail.order-shipped", data! { order_id => self.order_id })))
    }
}
```

```rust
mail::to(&customer).queue(OrderShipped { order_id: 42 }).await?;
```

Attachments added with `Attachment::from_url` are sent as `path`, which the i10 API refuses with HTTP 422; use `Attachment::from_bytes`, `Attachment::from_path`, or `Attachment::from_storage` instead.

## Templates and topics

Use `i10_laravel::Template` for hosted templates and `i10_laravel::Topic` for subscription topics:

```rust
use i10_laravel::{Template, Topic};
use laravel::mail::Message;
use laravel::view::{data, view};

let welcome = Message::new()
    .subject("Welcome to Acme")
    .with(Template::new("welcome").variable("CTA_LINK", "https://acme.test/start"));

let changelog = Message::new()
    .subject("What's new in October")
    .view(view("mail.changelog", data! { month => "October" }))
    .with(Topic::new("product-updates"));
```

## Coming from the built-in Resend mailer

1. Add `i10-laravel` to `Cargo.toml` and register `i10_laravel::I10ServiceProvider` in `src/app.rs`.
2. Change `MAIL_MAILER=resend` to `MAIL_MAILER=i10` in `.env`.
3. Replace `RESEND_API_KEY` with `I10_API_KEY`.
4. Replace `laravel::mail::resend::{Template, Topic}` with `i10_laravel::{Template, Topic}` and `laravel::config::mail::Resend` with `i10_laravel::I10Config`.
5. Keep your mailables, views, attachments, inline images, tags, headers, queued mail, failover lists (with `"i10"`), tracing, and test fakes unchanged.

## License

[MIT](LICENSE)
