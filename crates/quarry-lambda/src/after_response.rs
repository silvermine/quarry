//! Time after each response for background work, such as copying indexes to local disk.
//! Lambda freezes an execution environment once its handler returns, so work spawned by an
//! invocation only progresses during invocations. An extension registered in this process
//! keeps the invocation open after the handler returns, which Lambda allows without
//! delaying the response: the caller gets its answer when the handler returns, and the
//! environment takes no new request until the extension asks for the next event. The
//! extension waits while there is work, up to a configured time, never past the
//! invocation's deadline.

use std::time::Duration;

use http_body_util::BodyExt;
use lambda_runtime::Error;
use lambda_runtime_api_client::body::Body;
use lambda_runtime_api_client::{build_request, Client};
use quarry::clock::{Clock, SYSTEM_CLOCK};
use serde::Deserialize;
use tokio::sync::watch;

const EXTENSION_NAME: &str = "quarry-after-response";

/// How long before the invocation's deadline the extension lets the invocation end.
const DEADLINE_MARGIN: Duration = Duration::from_millis(500);

/// How often the extension checks whether work remains.
const POLL_INTERVAL: Duration = Duration::from_millis(20);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NextEvent {
   event_type: String,
   deadline_ms: u64,
}

/// Counts finished handler calls, so the extension knows when each response has gone.
#[derive(Clone)]
pub struct Responses {
   sender: watch::Sender<u64>,
}

impl Responses {
   pub fn record(&self) {
      self.sender.send_modify(|count| *count += 1);
   }
}

/// Registers the extension, which must happen before the runtime asks for its first event,
/// and starts its loop. Returns the counter the handler bumps after every response.
pub async fn start(budget: Duration, is_busy: impl Fn() -> bool + Send + 'static) -> Result<Responses, Error> {
   let client = Client::builder().build()?;
   let request = build_request()
      .method("POST")
      .uri("/2020-01-01/extension/register")
      .header("Lambda-Extension-Name", EXTENSION_NAME)
      .body(Body::from(br#"{"events":["INVOKE"]}"#.as_slice()))?;
   let response = client.call(request).await?;

   if !response.status().is_success() {
      return Err(format!("extension registration failed with {}", response.status()).into());
   }

   let id = response
      .headers()
      .get("Lambda-Extension-Identifier")
      .and_then(|value| value.to_str().ok())
      .ok_or("extension registration returned no identifier")?
      .to_string();
   let (sender, receiver) = watch::channel(0u64);

   tokio::spawn(async move {
      if let Err(err) = run(client, id, receiver, budget, is_busy).await {
         eprintln!("after-response extension stopped: {err}");
      }
   });
   Ok(Responses { sender })
}

async fn get_next_event(client: &Client, id: &str) -> Result<NextEvent, Error> {
   let request =
      build_request().method("GET").uri("/2020-01-01/extension/event/next").header("Lambda-Extension-Identifier", id).body(Body::empty())?;
   let body = client.call(request).await?.into_body().collect().await?.to_bytes();

   Ok(serde_json::from_slice(&body)?)
}

async fn run(
   client: Client,
   id: String,
   mut responses: watch::Receiver<u64>,
   budget: Duration,
   is_busy: impl Fn() -> bool,
) -> Result<(), Error> {
   let mut invocations = 0u64;

   loop {
      let event = get_next_event(&client, &id).await?;

      if event.event_type != "INVOKE" {
         return Ok(());
      }

      invocations += 1;
      responses.wait_for(|count| *count >= invocations).await?;

      let left = Duration::from_millis(event.deadline_ms.saturating_sub(SYSTEM_CLOCK.now().max(0) as u64)).saturating_sub(DEADLINE_MARGIN);
      let until = tokio::time::Instant::now() + budget.min(left);

      while is_busy() && tokio::time::Instant::now() < until {
         tokio::time::sleep(POLL_INTERVAL).await;
      }
   }
}
