//! Replays search requests against a server and stores its responses, then compares two
//! stored runs: which responses differ, in what, and by how much, and what each run cost
//! (docs/testing.md#comparing-two-builds). `USAGE` lists the flags.

mod compare;
mod costs;
mod differences;
mod replay;
mod run_file;

use std::path::PathBuf;
use std::process::ExitCode;
use std::str::FromStr;
use std::time::Duration;

use crate::compare::{Allowance, CompareArgs};
use crate::replay::ReplayArgs;

const USAGE: &str = "\
quarry-replay run --url <http://host:port> --requests <file> --out <file> [--label <text>]
   [--concurrency <n>] [--passes <n>] [--warm-up <n>] [--first <n>]
   [--count <n> --weights <file>] [--rate <per second>] [--seed <n>] [--timeout-ms <n>]
quarry-replay compare --before <run>... --after <run>... [--allow <kind>=<share>[:<size>]]...
   [--show <n>]

A request file has one JSON object per line: { \"index\", \"request\" }. A weights file has
one `index weight` pair per line. --warm-up sends that many requests first and stores no
answer. --first uses only that many requests from the start of the file. --timeout-ms is
how long to wait for each answer (30000). --show is how many of the worst cases of each
kind to print (5).

Exit codes: 0 when the command succeeds, 1 when compare finds more differences than it
allows, and 2 for an error.";

type Flags = Vec<(String, String)>;

fn parse_flags(values: impl Iterator<Item = String>) -> Result<Flags, String> {
   let mut values = values;
   let mut flags = Flags::new();

   while let Some(flag) = values.next() {
      let value = values.next().ok_or_else(|| format!("{flag} needs a value"))?;

      flags.push((flag, value));
   }

   Ok(flags)
}

fn parse<T: FromStr>(flag: &str, value: &str) -> Result<T, String> {
   value.parse().map_err(|_| format!("{flag} has a value that is not valid: {value}"))
}

fn parse_replay_args(flags: Flags) -> Result<ReplayArgs, String> {
   let mut args = ReplayArgs::default();

   for (flag, value) in flags {
      match flag.as_str() {
         "--url" => args.url = value.trim_end_matches('/').to_string(),
         "--requests" => args.requests = PathBuf::from(value),
         "--out" => args.out = PathBuf::from(value),
         "--label" => args.label = value,
         "--concurrency" => args.concurrency = parse(&flag, &value)?,
         "--passes" => args.passes = parse(&flag, &value)?,
         "--warm-up" => args.warm_up = parse(&flag, &value)?,
         "--first" => args.first = Some(parse(&flag, &value)?),
         "--count" => args.count = Some(parse(&flag, &value)?),
         "--weights" => args.weights = Some(PathBuf::from(value)),
         "--rate" => args.rate = Some(parse(&flag, &value)?),
         "--seed" => args.seed = parse(&flag, &value)?,
         "--timeout-ms" => args.timeout = Duration::from_millis(parse(&flag, &value)?),
         _ => return Err(format!("unknown flag {flag}")),
      }
   }

   args.check()?;
   Ok(args)
}

fn parse_compare_args(flags: Flags) -> Result<CompareArgs, String> {
   let mut args = CompareArgs { before: Vec::new(), after: Vec::new(), allowances: Vec::new(), show: 5 };

   for (flag, value) in flags {
      match flag.as_str() {
         "--before" => args.before.push(PathBuf::from(value)),
         "--after" => args.after.push(PathBuf::from(value)),
         "--allow" => args.allowances.push(value.parse::<Allowance>()?),
         "--show" => args.show = parse(&flag, &value)?,
         _ => return Err(format!("unknown flag {flag}")),
      }
   }

   if args.before.is_empty() || args.after.is_empty() {
      return Err("compare needs --before and --after".to_string());
   }

   Ok(args)
}

async fn run_command() -> Result<bool, String> {
   let mut values = std::env::args().skip(1).peekable();
   let command = values.next().unwrap_or_default();

   if values.peek().is_some_and(|flag| flag == "--help") {
      println!("{USAGE}");
      return Ok(true);
   }

   let flags = parse_flags(values)?;

   match command.as_str() {
      "run" => replay::replay(&parse_replay_args(flags)?).await.map(|()| true),
      "compare" => compare::compare(&parse_compare_args(flags)?),
      "help" | "--help" => {
         println!("{USAGE}");
         Ok(true)
      }
      _ => Err(format!("the first argument is run, compare, or help\n\n{USAGE}")),
   }
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> ExitCode {
   match run_command().await {
      Ok(true) => ExitCode::SUCCESS,
      Ok(false) => ExitCode::from(1),
      Err(message) => {
         eprintln!("{message}");
         ExitCode::from(2)
      }
   }
}
