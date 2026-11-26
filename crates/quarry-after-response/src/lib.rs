//! Time after each response of an AWS Lambda function for background work, such as
//! copying indexes to local disk. Lambda freezes an execution environment once its
//! handler returns, so work spawned by an invocation only progresses during invocations.
//! An extension registered in the function's own process keeps the invocation open after
//! the handler returns, which Lambda allows without delaying the response: the caller
//! gets its answer when the handler returns, and the environment takes no new request
//! until the extension asks for the next event. The extension waits while there is work,
//! up to a configured time, never past the invocation's deadline.
//!
//! Lambda accepts the registration only while the environment starts, before the runtime
//! asks for its first event. A host with an async start calls [`start`]. A host whose
//! start cannot wait for a future, such as a Node.js module that loads, calls
//! [`start_blocking`].

use std::time::Duration;

use http_body_util::BodyExt;
use lambda_runtime_api_client::body::Body;
use lambda_runtime_api_client::{build_request, Client};
use quarry::clock::{Clock, SYSTEM_CLOCK};
use serde::Deserialize;
use tokio::sync::watch;

pub type Error = Box<dyn std::error::Error + Send + Sync>;

const EXTENSION_NAME: &str = "quarry-after-response";

/// How long before the invocation's deadline the extension lets the invocation end.
const DEADLINE_MARGIN: Duration = Duration::from_millis(500);

/// How often the extension checks whether work remains.
const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// The environment variable that Lambda sets to the address of its runtime API.
const RUNTIME_API: &str = "AWS_LAMBDA_RUNTIME_API";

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

/// Whether this process runs in a Lambda execution environment, where an extension can
/// register.
pub fn is_on_lambda() -> bool {
   std::env::var(RUNTIME_API).is_ok_and(|address| !address.is_empty())
}

async fn register(client: &Client) -> Result<String, Error> {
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

   Ok(id)
}

/// Registers the extension, which must happen before the runtime asks for its first event,
/// and starts its loop. Returns the counter the handler bumps after every response.
pub async fn start(budget: Duration, is_busy: impl Fn() -> bool + Send + 'static) -> Result<Responses, Error> {
   let client = Client::builder().build()?;
   let id = register(&client).await?;
   let (sender, receiver) = watch::channel(0u64);

   tokio::spawn(async move {
      if let Err(err) = run(client, id, receiver, budget, is_busy).await {
         eprintln!("after-response extension stopped: {err}");
      }
   });
   Ok(Responses { sender })
}

/// [`start`] for a host that cannot wait for a future while it starts: registers the
/// extension on a thread of its own, returns once Lambda accepted or refused it, and
/// leaves the extension's loop on that thread.
pub fn start_blocking(budget: Duration, is_busy: impl Fn() -> bool + Send + 'static) -> Result<Responses, Error> {
   let (registered, registration) = std::sync::mpsc::channel::<Result<Responses, String>>();

   std::thread::Builder::new().name(EXTENSION_NAME.to_string()).spawn(move || {
      let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
         Ok(runtime) => runtime,
         Err(err) => {
            let _ = registered.send(Err(err.to_string()));
            return;
         }
      };

      runtime.block_on(async move {
         let started = async {
            let client = Client::builder().build()?;
            let id = register(&client).await?;

            Ok::<_, Error>((client, id))
         };

         match started.await {
            Err(err) => {
               let _ = registered.send(Err(err.to_string()));
            }
            Ok((client, id)) => {
               let (sender, receiver) = watch::channel(0u64);
               let _ = registered.send(Ok(Responses { sender }));

               if let Err(err) = run(client, id, receiver, budget, is_busy).await {
                  eprintln!("after-response extension stopped: {err}");
               }
            }
         }
      });
   })?;

   registration.recv().map_err(|_| "the after-response extension's thread stopped")?.map_err(Error::from)
}

async fn get_next_event(client: &Client, id: &str) -> Result<NextEvent, Error> {
   let request =
      build_request().method("GET").uri("/2020-01-01/extension/event/next").header("Lambda-Extension-Identifier", id).body(Body::empty())?;
   let body = client.call(request).await?.into_body().collect().await?.to_bytes();

   Ok(serde_json::from_slice(&body)?)
}

/// What is left of the invocation, less the margin the extension leaves the platform.
fn time_left(deadline_ms: u64) -> Duration {
   Duration::from_millis(deadline_ms.saturating_sub(SYSTEM_CLOCK.now().max(0) as u64)).saturating_sub(DEADLINE_MARGIN)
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

      // A handler that never records its response must not hold the invocation open past
      // its deadline, so the wait for the response ends there too.
      let wait = responses.wait_for(|count| *count >= invocations);
      let is_responded = match tokio::time::timeout(time_left(event.deadline_ms), wait).await {
         Ok(Ok(_)) => true,
         Ok(Err(err)) => return Err(err.into()),
         Err(_) => false,
      };

      if !is_responded {
         eprintln!("after-response extension: invocation {invocations} recorded no response");
         invocations = *responses.borrow();
         continue;
      }

      let until = tokio::time::Instant::now() + budget.min(time_left(event.deadline_ms));

      while is_busy() && tokio::time::Instant::now() < until {
         tokio::time::sleep(POLL_INTERVAL).await;
      }
   }
}
