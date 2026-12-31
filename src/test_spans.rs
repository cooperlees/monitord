//! Captures the spans a test creates.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::subscriber::DefaultGuard;
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
use tracing_subscriber::Registry;

type Fields = HashMap<&'static str, String>;

struct Span {
    id: Id,
    name: &'static str,
    fields: Fields,
}

#[derive(Clone, Default)]
pub(crate) struct Spans(Arc<Mutex<Vec<Span>>>);

/// Capture spans on this thread until the guard is dropped.
pub(crate) fn capture() -> (Spans, DefaultGuard) {
    let spans = Spans::default();
    let subscriber = Registry::default().with(spans.clone());
    (spans, tracing::subscriber::set_default(subscriber))
}

impl Spans {
    /// The fields of the span called `span` whose `field` is `value`.
    pub fn find(&self, span: &str, field: &str, value: &str) -> Fields {
        let spans = self.0.lock().expect("spans lock");
        let found = spans
            .iter()
            .find(|s| s.name == span && s.fields.get(field).is_some_and(|v| v == value));
        found.expect("no such span").fields.clone()
    }
}

struct Recorder<'a>(&'a mut Fields);

impl Visit for Recorder<'_> {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(field.name(), value.to_string());
    }
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.0.insert(field.name(), format!("{value:?}"));
    }
}

impl Layer<Registry> for Spans {
    fn on_new_span(&self, attributes: &Attributes<'_>, id: &Id, context: Context<'_, Registry>) {
        let mut fields = Fields::new();
        attributes.record(&mut Recorder(&mut fields));
        let span = context.span(id).expect("new span exists");
        self.0.lock().expect("spans lock").push(Span {
            id: id.clone(),
            name: span.name(),
            fields,
        });
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, _: Context<'_, Registry>) {
        let mut spans = self.0.lock().expect("spans lock");
        // Ids are reused once a span is closed
        if let Some(span) = spans.iter_mut().rev().find(|span| span.id == *id) {
            values.record(&mut Recorder(&mut span.fields));
        }
    }
}
