//! Run the terminal CLI with OpenAI inference routed to a loopback TLS fixture.

#[path = "../src/main.rs"]
mod cli;

use cli::{
    agent_factory, catalogue, clipboard, dialog, run_description, session, session_data, status,
};
use cocoa::{auth, config};
use std::{collections::BTreeMap, net::SocketAddrV4, process::ExitCode};

fn main() -> ExitCode {
    cli::main()
}

async fn resolve_model_limits(candidates: &mut BTreeMap<String, Vec<config::ResolvedAlias>>) {
    // Complete limits keep the fixture from calling either hosted catalogue.
    for candidate in candidates.values_mut().flatten() {
        candidate.model_limits.context_tokens = Some(100_000);
        candidate.model_limits.output_tokens = Some(16_000);
    }
    cli::resolve_model_limits(candidates).await;
}

fn inference_transport() -> reqwest::ClientBuilder {
    let address = std::env::var("COCOA_FIXTURE_OPENAI_ADDRESS")
        .ok()
        .and_then(|value| value.parse::<SocketAddrV4>().ok())
        .filter(|address| address.ip().is_loopback());
    let certificate = reqwest::Certificate::from_der(include_bytes!(
        "../../cocoa-llm/tests/fixtures/chatgpt-cert.der"
    ));
    match (address, certificate) {
        (Some(address), Ok(certificate)) => cli::inference_transport()
            .tls_certs_only([certificate])
            .resolve("api.openai.com", address.into()),
        _ => {
            eprintln!("terminal OpenAI fixture requires a loopback address and test certificate");
            std::process::exit(125);
        }
    }
}
