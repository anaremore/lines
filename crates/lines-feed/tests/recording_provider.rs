//! OCR finding 46: a recording of an extension source is decoded through the extension's
//! `recording_provider`, never its live `provider`, so decoding it in the same process (a
//! backtest, a replay beside the sources) can't change what the live feeds share.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::Result;
use lines_core::{Capabilities, ContractKey, Product, ProductId, UtcMillis};
use lines_feed::catalog;
use lines_feed::extension::{self, BoxFuture, DynTransport, SourceExtension};
use lines_feed::provider::{
    Frame, MarketEvent, Outgoing, Provider, ProviderSession, SessionError, StartContext,
};
use lines_feed::recorded::RecordedEvents;
use lines_feed::recording::{FORMAT_VERSION, Header, Writer};

struct Prov;

impl Provider for Prov {
    fn id(&self) -> &'static str {
        "recprov-ext"
    }
    fn protocol(&self) -> String {
        "recprov-1".into()
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }
    fn supports(&self, product: &Product) -> bool {
        product.id == catalog::ES
    }
    fn new_session(
        &self,
        _product: &Product,
        _contract: Option<ContractKey>,
    ) -> Result<Box<dyn ProviderSession>, SessionError> {
        Ok(Box::new(Quiet))
    }
}

struct Quiet;

impl ProviderSession for Quiet {
    fn start(&mut self, _ctx: StartContext, _out: &mut Vec<Outgoing>) {}
    fn on_frame(
        &mut self,
        _frame: &Frame,
        _now: UtcMillis,
        _events: &mut Vec<MarketEvent>,
        _out: &mut Vec<Outgoing>,
    ) -> Result<(), SessionError> {
        Ok(())
    }
}

static FOR_RECORDINGS: AtomicUsize = AtomicUsize::new(0);

struct Ext;

impl SourceExtension for Ext {
    fn api_version(&self) -> u32 {
        extension::API_VERSION
    }
    fn name(&self) -> &'static str {
        "recprov"
    }
    fn help(&self) -> &'static str {
        "A test-only source."
    }
    fn provider(&self) -> Arc<dyn Provider> {
        Arc::new(Prov)
    }
    fn recording_provider(&self) -> Arc<dyn Provider> {
        FOR_RECORDINGS.fetch_add(1, Ordering::SeqCst);
        Arc::new(Prov)
    }
    fn default_product(&self) -> ProductId {
        catalog::ES
    }
    fn connect(
        &self,
        _product: &Product,
        _contract: Option<ContractKey>,
    ) -> BoxFuture<'static, Result<Box<dyn DynTransport>>> {
        Box::pin(async { anyhow::bail!("never connects") })
    }
    fn local_store(&self) -> bool {
        false
    }
}

#[test]
fn a_recording_decodes_through_the_recording_provider() {
    extension::register(Arc::new(Ext)).unwrap();
    let dir = lines_core::scratch::Scratch::new("recording-provider");
    let path = dir.join("recprov.lfr");
    let header = Header {
        start_wall_ms: 1_794_060_000_000,
        provider: "recprov-ext".into(),
        protocol: "recprov-1".into(),
        product: "ES".into(),
        contract: None,
        version: FORMAT_VERSION,
    };
    let mut w = Writer::create(&path, &header).unwrap();
    w.flush().unwrap();
    drop(w);
    let before = FOR_RECORDINGS.load(Ordering::SeqCst);
    RecordedEvents::open(&path).unwrap();
    assert_eq!(FOR_RECORDINGS.load(Ordering::SeqCst), before + 1);
}
