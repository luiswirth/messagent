//! messagent: message your agent in a messaging app, like a friend.

mod channel;
mod markdown;
mod telegram;

use std::path::PathBuf;

use anyhow::{Context, Result, anyhow};
use clap::Parser;

/// Links agents' IO, MindIO's inbox and outbox, to one Telegram bot, each agent in a topic of its own in each
/// person's chat with the bot: what a person writes in an agent's topic is delivered into its inbox
/// as from `telegram:<name>`, and what the agent writes into its outbox for `telegram:<name>`
/// reaches its topic in that person's chat. It serves every agent whose IO is in the directory,
/// and an agent's topic is created with the first item it writes for that person.
#[derive(Parser)]
#[command(version)]
struct Cli {
  /// A file holding the bot's token, from BotFather.
  #[arg(long, value_name = "FILE")]
  bot_token: PathBuf,
  /// The directory of the agents' IO, each `<dir>/<agent>`; by default `~/.agents/mindio`.
  #[arg(long, value_name = "DIR")]
  agents: Option<PathBuf>,
  /// A person who may write to the bot, as `<telegram id>=<name>`, such as `9118774471=luis`;
  /// repeated for several. Everyone else is ignored.
  #[arg(long, value_name = "ID=NAME", required = true)]
  person: Vec<String>,
  /// Where its own state is kept.
  #[arg(long, value_name = "DIR")]
  state: PathBuf,
  /// The Bot API, if not Telegram's own, such as a fake one for tests.
  #[arg(long, default_value = telegram::API)]
  telegram_api: String,
}

#[tokio::main]
async fn main() -> Result<()> {
  let cli = Cli::parse();
  let token = std::fs::read_to_string(&cli.bot_token)
    .with_context(|| format!("can't read {}", cli.bot_token.display()))?;
  let people = cli
    .person
    .iter()
    .map(|p| {
      let (id, name) = p
        .split_once('=')
        .ok_or_else(|| anyhow!("--person is `<telegram id>=<name>`, not `{p}`"))?;
      let valid = !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
      if !valid {
        return Err(anyhow!("a name is letters, digits and `-`, not `{name}`"));
      }
      Ok((
        id.parse().context("a Telegram id is a number")?,
        name.to_string(),
      ))
    })
    .collect::<Result<_>>()?;
  let dir = match cli.agents {
    Some(dir) => dir,
    None => {
      let home = std::env::var_os("HOME").ok_or_else(|| anyhow!("HOME is not set"))?;
      PathBuf::from(home).join(".agents/mindio")
    }
  };
  channel::serve(channel::Settings {
    bot: telegram::Bot::new(&cli.telegram_api, token.trim()),
    dir,
    people,
    state: cli.state,
  })
  .await
}
