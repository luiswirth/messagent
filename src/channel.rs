//! messagent's Telegram channel: one bot for the agents whose IO, their MindIO, is in one
//! directory, each in a topic of its own in each person's private chat with the bot, and linked to
//! the agent's inbox and outbox like a subscriber. What a person writes in an agent's topic is
//! delivered into that agent's inbox, as an event; what the agent writes into its outbox for
//! `telegram:<name>` goes to its topic in that person's chat. An agent's topic is created with the
//! first item it writes for that person, so no list of agents is kept: writing is the declaration.
//!
//! It fetches Telegram's updates by long polling, so it listens on nothing, and watches the
//! directory, and each agent's outbox's and inbox's `new/`, by filesystem notifications. Its state directory holds the offset
//! of the updates, per bot (`offset-<bot id>`), each agent's topic in each chat
//! (`topics.json`, by `<chat>/<agent>`), and the inbox items not yet taken in, each with its
//! message, to mark it 👀 once the agent takes it (`unseen.json`, by `<agent>/<item>`).

use std::{
  collections::BTreeMap,
  fs,
  io::{Read, Write},
  os::unix::fs::{OpenOptionsExt, PermissionsExt},
  path::{Path, PathBuf},
  sync::{Arc, Mutex},
  time::Duration,
};

use anyhow::{Context, Result, anyhow};
use mindio::{Kind, MindIo, Outgoing};
use notify::{EventKind, Watcher, event::ModifyKind};
use serde_json::Value;
use tokio::sync::mpsc;

use crate::{
  markdown,
  telegram::{self, Bot, Message, To, Upload, User},
};

/// The prefix of the names this channel serves, both ways: the person `luis` writes as
/// `telegram:luis`, and an outbox item for `telegram:luis` reaches them. No Vibe Together name
/// holds a `:`, so no participant there passes for one of these people.
pub const CHANNEL: &str = "telegram";
/// The name messagent's own items in the inbox come from, such as an outbox item it couldn't send.
pub const SELF: &str = "messagent";
/// The most messages one outbox item becomes; the rest is cut.
const MAX_PIECES: usize = 20;
/// The longest piece of markdown, leaving room for its tags as HTML.
const PIECE: usize = 3000;

/// How often the directory of the agents' IO is read again, for an agent whose IO was completed
/// after its folder appeared.
const RESCAN: Duration = Duration::from_secs(60);

/// Whether a folder's name is an agent's, which its topic takes.
fn is_agent(name: &str) -> bool {
  !name.is_empty()
    && name.len() <= 128
    && name
      .bytes()
      .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// What the channel runs with.
pub struct Settings {
  pub bot: Bot,
  /// The directory of the agents' IO, each `<dir>/<agent>`.
  pub dir: PathBuf,
  /// The people who may write to the bot, by Telegram id, each with their name.
  pub people: Vec<(i64, String)>,
  pub state: PathBuf,
}

struct Channel {
  bot: Bot,
  dir: PathBuf,
  /// The agents whose outbox and inbox are watched, with their watchers.
  watched: Mutex<BTreeMap<String, Vec<notify::RecommendedWatcher>>>,
  people: Vec<(i64, String)>,
  state: PathBuf,
  /// Each agent's topic in each chat, by `<chat>/<agent>`.
  topics: Mutex<BTreeMap<String, i64>>,
  /// The inbox items not yet taken in, by `<agent>/<item>`, each with its chat and message.
  unseen: Mutex<BTreeMap<String, (i64, i64)>>,
}

/// Reads a JSON state file, empty where there is none yet.
fn read_state<T: serde::de::DeserializeOwned + Default>(path: &Path) -> Result<T> {
  match fs::read(path) {
    Ok(bytes) => serde_json::from_slice(&bytes).with_context(|| format!("{}", path.display())),
    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
    Err(e) => Err(e.into()),
  }
}

/// Writes a file readable by its owner alone, whole or not at all.
fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
  let temporary = path.with_extension("new");
  let mut file = fs::OpenOptions::new()
    .write(true)
    .create(true)
    .truncate(true)
    .mode(0o600)
    .open(&temporary)?;
  file.write_all(bytes)?;
  file.sync_all()?;
  fs::rename(&temporary, path)?;
  Ok(())
}

impl Channel {
  fn io(&self, agent: &str) -> MindIo {
    MindIo::new(self.dir.join(agent))
  }

  fn name_of(&self, user: i64) -> Option<&str> {
    self
      .people
      .iter()
      .find(|(id, _)| *id == user)
      .map(|(_, n)| n.as_str())
  }

  fn chat_of(&self, name: &str) -> Option<i64> {
    self
      .people
      .iter()
      .find(|(_, n)| n == name)
      .map(|(id, _)| *id)
  }

  fn save(&self, file: &str, value: &impl serde::Serialize) {
    let saved = serde_json::to_vec(value)
      .map_err(anyhow::Error::from)
      .and_then(|bytes| write_private(&self.state.join(file), &bytes));
    if let Err(e) = saved {
      eprintln!("messagent: can't save {file}: {e:#}");
    }
  }

  /// The agent whose topic in `chat` is `topic`.
  fn agent_of(&self, chat: i64, topic: Option<i64>) -> Option<String> {
    let topic = topic?;
    let prefix = format!("{chat}/");
    let topics = self.topics.lock().expect("no holder panics");
    topics
      .iter()
      .find(|(key, t)| **t == topic && key.starts_with(&prefix))
      .map(|(key, _)| key[prefix.len()..].to_string())
  }

  /// The agent's topic in `chat`, created where it has none yet.
  async fn topic(&self, chat: i64, agent: &str) -> Result<i64> {
    let key = format!("{chat}/{agent}");
    if let Some(topic) = self.topics.lock().expect("no holder panics").get(&key) {
      return Ok(*topic);
    }
    let topic = self
      .bot
      .create_topic(chat, agent)
      .await
      .with_context(|| format!("can't create the topic {agent}"))?;
    let mut topics = self.topics.lock().expect("no holder panics");
    topics.insert(key, topic);
    self.save("topics.json", &*topics);
    Ok(topic)
  }

  /// Forgets the agent's topic in `chat`, once it is gone, so that the next message creates it anew.
  fn forget_topic(&self, chat: i64, agent: &str) {
    let mut topics = self.topics.lock().expect("no holder panics");
    topics.remove(&format!("{chat}/{agent}"));
    self.save("topics.json", &*topics);
  }

  /// The names of the agents with a topic in `chat`, as a person reads them.
  fn names(&self, chat: i64) -> String {
    let prefix = format!("{chat}/");
    let topics = self.topics.lock().expect("no holder panics");
    let names: Vec<&str> = topics
      .keys()
      .filter_map(|key| key.strip_prefix(&prefix))
      .collect();
    names.join(", ")
  }

  async fn tell(&self, to: To, text: &str) {
    if let Err(e) = self.bot.send(to, text, false, true).await {
      eprintln!("messagent: can't tell chat {}: {e}", to.chat);
    }
  }

  /// Tells an agent something of messagent's own, through its inbox, as an event.
  fn notice(&self, agent: &str, text: &str) {
    let delivered = self.io(agent).deliver(
      format!("messagent: {text}\n").as_bytes(),
      SELF,
      "txt",
      Kind::Event,
      &[],
    );
    if let Err(e) = delivered {
      eprintln!("messagent: can't tell the agent: {e}");
    }
  }

  /// Takes in one message from Telegram: one of the people's, in an agent's topic of their private
  /// chat with the bot.
  async fn message(&self, message: &Message, edited: bool) {
    let Some(from) = message.from.as_ref().filter(|f| !f.is_bot) else {
      return;
    };
    // Only the people of the config reach the agent, in their private chat: the rest is ignored.
    let Some(name) = self.name_of(from.id).map(str::to_string) else {
      return;
    };
    if !message.chat.private() || message.sender_chat.is_some() {
      return;
    }
    let chat = message.chat.id;
    let here = To {
      chat,
      topic: message.message_thread_id,
    };
    let start = !edited
      && message
        .text
        .as_deref()
        .is_some_and(|t| t.split_whitespace().next() == Some("/start"));
    let Some(agent) = self.agent_of(chat, message.message_thread_id) else {
      let names = self.names(chat);
      let text = if names.is_empty() {
        "Each agent gets a topic of its own here with the first message it writes you. What you write in one reaches that agent.".to_string()
      } else {
        format!(
          "Each agent has a topic of its own here: {names}. What you write in one reaches that agent; an agent without one gets it with the first message it writes you."
        )
      };
      return self.tell(here, &text).await;
    };
    if start {
      return self
        .tell(
          here,
          "What you write here reaches the agent's inbox, and its answers come back here.",
        )
        .await;
    }
    if let Err(e) = self.carry(&agent, message, from, &name, edited).await {
      eprintln!("messagent: a message didn't reach the inbox: {e:#}");
      self
        .tell(here, &format!("That didn't reach the agent: {e}"))
        .await;
    }
  }

  /// Delivers a message into the inbox as its sender's: its file first where it has one, then a
  /// text that says where it is from, what it replies to, and where an answer goes.
  async fn carry(
    &self,
    agent: &str,
    message: &Message,
    from: &User,
    name: &str,
    edited: bool,
  ) -> Result<()> {
    let io = &self.io(agent);
    let who = format!("{CHANNEL}:{name}");
    let mut header = format!("Telegram message from {who}");
    if let Some(username) = &from.username {
      header += &format!(" (@{})", telegram::label(username, 40));
    }
    if edited {
      header += ", edited";
    }
    if let Some(forward) = &message.forward_origin {
      header += &format!(", forwarded from {}", telegram::origin(forward));
    }
    if let Some(replied) = &message.reply_to_message {
      let quoted = replied
        .text
        .as_deref()
        .or(replied.caption.as_deref())
        .unwrap_or("(no text)");
      header += &format!(", replying to: \"{}\"", telegram::label(quoted, 300));
    }
    let mut lines = vec![format!("{header}:")];
    let mut delivered = Vec::new();
    if let Some((id, size, ext, kind)) = file_of(message) {
      if size.unwrap_or(0) > telegram::DOWNLOAD_LIMIT {
        return Err(anyhow!("the file is too large"));
      }
      let bytes = self.bot.download(&id).await?;
      // Quiet: the text after it is the event, and wakes for both.
      let file = file_name(&io.inbox().deliver(&bytes[..], &who, &ext)?);
      lines.push(format!("[{kind}: the inbox item {file}]"));
      delivered.push(file);
    }
    if let Some(text) = message.text.as_deref().or(message.caption.as_deref()) {
      lines.push(text.to_string());
    }
    lines.push(format!(
      "(An answer is an item for {who} in the outbox {}.)",
      io.outbox().root.display()
    ));
    let text = lines.join("\n");
    let file = io.deliver(text.as_bytes(), &who, "txt", Kind::Event, &[])?;
    delivered.push(file_name(&file));
    let mut unseen = self.unseen.lock().expect("no holder panics");
    for file in delivered {
      unseen.insert(
        format!("{agent}/{file}"),
        (message.chat.id, message.message_id),
      );
    }
    self.save("unseen.json", &*unseen);
    Ok(())
  }

  /// Whether an item, by `<agent>/<item>`, is still in its inbox's `new/`; one of an agent gone
  /// counts as taken.
  fn is_new(&self, key: &str) -> bool {
    key.split_once('/').is_some_and(|(name, file)| {
      is_agent(name) && self.io(name).inbox().new_dir().join(file).exists()
    })
  }

  /// Marks 👀 the messages whose items the agent has taken in.
  async fn seen(&self) {
    let taken: Vec<(String, (i64, i64))> = {
      let unseen = self.unseen.lock().expect("no holder panics");
      unseen
        .iter()
        .filter(|(key, _)| !self.is_new(key))
        .map(|(file, at)| (file.clone(), *at))
        .collect()
    };
    if taken.is_empty() {
      return;
    }
    let mut marked = Vec::new();
    for (_, at) in &taken {
      if !marked.contains(at) {
        if let Err(e) = self.bot.react(at.0, at.1, "👀").await {
          eprintln!("messagent: can't mark a message seen: {e}");
        }
        marked.push(*at);
      }
    }
    let mut unseen = self.unseen.lock().expect("no holder panics");
    for (key, _) in taken {
      unseen.remove(&key);
    }
    self.save("unseen.json", &*unseen);
  }

  /// Sends every item of an agent's outbox for this channel to its person, in the agent's topic.
  async fn send_all(&self, agent: &str) {
    let prefix = format!("{CHANNEL}:");
    let items = match self.io(agent).outbox().take(|who| who.starts_with(&prefix)) {
      Ok(items) => items,
      Err(e) => return eprintln!("messagent: can't take from the outbox: {e}"),
    };
    for item in items {
      if let Err(e) = self.send(agent, &item).await {
        let file = file_name(&item.path);
        eprintln!("messagent: {file} wasn't sent: {e:#}");
        self.notice(
          agent,
          &format!(
            "the outbox item {file} for {} wasn't sent: {e}",
            item.recipient
          ),
        );
      }
    }
  }

  /// Sends one outbox item by its type: markdown and text as text, a JPEG as a photo, `json` as
  /// Telegram's own `sendMessage`, and anything else as a file. A topic found gone is created anew,
  /// once.
  async fn send(&self, agent: &str, item: &Outgoing) -> Result<()> {
    let name = &item.recipient[CHANNEL.len() + 1..];
    let chat = self
      .chat_of(name)
      .ok_or_else(|| anyhow!("{} is no one this bot knows", item.recipient))?;
    // An item may still stream: it is sent once whole.
    let path = item.path.clone();
    let bytes = tokio::task::spawn_blocking(move || {
      let mut bytes = Vec::new();
      mindio::follow(&path)?.read_to_end(&mut bytes)?;
      std::io::Result::Ok(bytes)
    })
    .await??;
    let ext = item.ext.to_ascii_lowercase();
    let mut delay = Duration::from_secs(1);
    let mut recreated = false;
    loop {
      let chat = To {
        chat,
        topic: Some(self.topic(chat, agent).await?),
      };
      let sent = match ext.as_str() {
        "md" | "txt" => {
          self
            .text(chat, &String::from_utf8_lossy(&bytes), ext == "md")
            .await
        }
        "json" => self.native(chat, &bytes).await,
        _ => {
          let photo = matches!(ext.as_str(), "jpg" | "jpeg");
          let upload = Upload {
            filename: format!("file.{ext}"),
            mime: mime_of(&ext).to_string(),
            bytes: bytes.clone(),
          };
          let (method, field) = if photo {
            ("sendPhoto", "photo")
          } else {
            ("sendDocument", "document")
          };
          self
            .bot
            .send_file(method, field, &upload, chat.body())
            .await
            .map(drop)
            .map_err(anyhow::Error::from)
        }
      };
      match sent {
        Ok(()) => return Ok(()),
        Err(e)
          if !recreated
            && e
              .downcast_ref::<telegram::Error>()
              .is_some_and(telegram::Error::topic_gone) =>
        {
          self.forget_topic(chat.chat, agent);
          recreated = true;
        }
        Err(e)
          if e
            .downcast_ref::<telegram::Error>()
            .is_some_and(telegram::Error::transient)
            && delay <= Duration::from_secs(60) =>
        {
          tokio::time::sleep(delay).await;
          delay *= 2;
        }
        Err(e) => return Err(e),
      }
    }
  }

  /// Sends a text, markdown as Telegram's HTML; formatting Telegram refuses goes as plain text.
  async fn text(&self, chat: To, text: &str, markdown: bool) -> Result<()> {
    let mut pieces = telegram::split(text, PIECE);
    if pieces.len() > MAX_PIECES {
      pieces.truncate(MAX_PIECES);
      pieces.push("[cut: too long for Telegram]".into());
    }
    for piece in pieces {
      let html = if markdown {
        markdown::to_html(&piece)
      } else {
        markdown::escape(&piece)
      };
      let sent = if html.encode_utf16().count() <= telegram::TEXT_LIMIT {
        self.bot.send(chat, &html, true, false).await
      } else {
        Err(telegram::Error::Refused {
          code: 400,
          description: "too long".into(),
        })
      };
      match sent {
        Ok(_) => {}
        Err(telegram::Error::Refused { code: 400, .. }) => {
          for part in telegram::split(&piece, telegram::TEXT_LIMIT) {
            self.bot.send(chat, &part, false, false).await?;
          }
        }
        Err(e) => return Err(e.into()),
      }
    }
    Ok(())
  }

  /// Sends a message in Telegram's own format, with these fields alone, so that it reaches this
  /// chat and does nothing else.
  async fn native(&self, chat: To, body: &[u8]) -> Result<()> {
    const FIELDS: &[&str] = &[
      "text",
      "parse_mode",
      "entities",
      "link_preview_options",
      "disable_notification",
    ];
    let given: serde_json::Map<String, Value> =
      serde_json::from_slice(body).context("a Telegram message is a JSON object")?;
    let mut message = serde_json::Map::new();
    for field in FIELDS {
      if let Some(value) = given.get(*field) {
        message.insert(field.to_string(), value.clone());
      }
    }
    if !message.contains_key("text") {
      return Err(anyhow!("a Telegram message has a text"));
    }
    if let Value::Object(to) = chat.body() {
      message.extend(to);
    }
    self
      .bot
      .send_raw("sendMessage", Value::Object(message))
      .await?;
    Ok(())
  }
}

/// A message's file, where it has one: its id, size, its item's extension, and what it is.
fn file_of(message: &Message) -> Option<(String, Option<u64>, String, &'static str)> {
  if let Some(photo) = message.photo.last() {
    return Some((
      photo.file_id.clone(),
      photo.file_size,
      "jpg".into(),
      "a photo",
    ));
  }
  for (document, kind, fallback) in [
    (&message.document, "a file", "bin"),
    (&message.voice, "a voice note", "ogg"),
    (&message.audio, "an audio", "mp3"),
    (&message.video, "a video", "mp4"),
  ] {
    if let Some(d) = document {
      let ext = d
        .file_name
        .as_deref()
        .and_then(|f| f.rsplit_once('.'))
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .filter(|ext| {
          !ext.is_empty() && ext.len() <= 8 && ext.bytes().all(|b| b.is_ascii_alphanumeric())
        })
        .unwrap_or_else(|| fallback.into());
      return Some((d.file_id.clone(), d.file_size, ext, kind));
    }
  }
  None
}

/// The MIME type of an extension, for a file sent.
fn mime_of(ext: &str) -> &'static str {
  match ext {
    "png" => "image/png",
    "jpg" | "jpeg" => "image/jpeg",
    "gif" => "image/gif",
    "webp" => "image/webp",
    "pdf" => "application/pdf",
    "ogg" => "audio/ogg",
    "mp3" => "audio/mpeg",
    "mp4" => "video/mp4",
    "csv" => "text/csv",
    _ => "application/octet-stream",
  }
}

/// Watches a directory, waking `wake` on each change in it.
fn watch(dir: &Path, wake: mpsc::UnboundedSender<()>) -> Result<notify::RecommendedWatcher> {
  // Only an item arriving or leaving counts: reading the directory, as each scan does, is an
  // event too on Linux, and would wake the next scan for good.
  let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
    let moved = event.is_ok_and(|e| {
      matches!(
        e.kind,
        EventKind::Create(_) | EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
      )
    });
    if moved {
      let _ = wake.send(());
    }
  })?;
  watcher.watch(dir, notify::RecursiveMode::NonRecursive)?;
  Ok(watcher)
}

/// Runs `work` once now and again after each change of `dir`, for good.
fn on_change<F, Fut>(dir: &Path, work: F) -> Result<notify::RecommendedWatcher>
where
  F: Fn() -> Fut + Send + 'static,
  Fut: Future<Output = ()> + Send,
{
  let (wake, mut woken) = mpsc::unbounded_channel();
  let watcher = watch(dir, wake)?;
  tokio::spawn(async move {
    loop {
      work().await;
      if woken.recv().await.is_none() {
        return;
      }
      while woken.try_recv().is_ok() {}
    }
  });
  Ok(watcher)
}

/// An item's file name, by which `unseen.json` keeps it.
fn file_name(path: &Path) -> String {
  path
    .file_name()
    .map(|name| name.to_string_lossy().into_owned())
    .unwrap_or_default()
}

impl Channel {
  /// Watches the outbox and inbox of each agent in the directory not watched yet, whose IO is
  /// complete.
  fn scan(self: &Arc<Self>) {
    let entries = match fs::read_dir(&self.dir) {
      Ok(entries) => entries,
      Err(e) => return eprintln!("messagent: can't read {}: {e}", self.dir.display()),
    };
    for entry in entries.flatten() {
      let name = entry.file_name().to_string_lossy().into_owned();
      if !is_agent(&name)
        || self
          .watched
          .lock()
          .expect("no holder panics")
          .contains_key(&name)
      {
        continue;
      }
      let io = self.io(&name);
      let (outbox, inbox) = (io.outbox().new_dir(), io.inbox().new_dir());
      if !outbox.is_dir() || !inbox.is_dir() {
        continue;
      }
      let (sender, agent) = (self.clone(), name.clone());
      let sending = on_change(&outbox, move || {
        let (sender, agent) = (sender.clone(), agent.clone());
        async move { sender.send_all(&agent).await }
      });
      let seer = self.clone();
      let seeing = on_change(&inbox, move || {
        let seer = seer.clone();
        async move { seer.seen().await }
      });
      match (sending, seeing) {
        (Ok(sending), Ok(seeing)) => {
          let mut watched = self.watched.lock().expect("no holder panics");
          watched.insert(name, vec![sending, seeing]);
        }
        (Err(e), _) | (_, Err(e)) => eprintln!("messagent: can't watch {name}'s IO: {e:#}"),
      }
    }
  }
}

/// Runs the channel for good.
pub async fn serve(settings: Settings) -> Result<()> {
  fs::create_dir_all(&settings.state)?;
  fs::set_permissions(&settings.state, fs::Permissions::from_mode(0o700))?;
  fs::create_dir_all(&settings.dir)?;
  let topics = read_state(&settings.state.join("topics.json"))?;
  let mut unseen: BTreeMap<String, (i64, i64)> = read_state(&settings.state.join("unseen.json"))?;
  // An item kept before the agents had topics names no agent: it is let go.
  unseen.retain(|key, _| key.contains('/'));
  let me = settings.bot.me().await.context("the bot's token")?;
  let channel = Arc::new(Channel {
    bot: settings.bot,
    dir: settings.dir,
    watched: Mutex::new(BTreeMap::new()),
    people: settings.people,
    state: settings.state,
    topics: Mutex::new(topics),
    unseen: Mutex::new(unseen),
  });
  eprintln!(
    "messagent: serving the agents in {} as @{}",
    channel.dir.display(),
    me.username.as_deref().unwrap_or("?")
  );
  // A new agent's folder is scanned once it appears, and every agent again now and then, for one
  // whose IO was completed after its folder appeared.
  let scanner = channel.clone();
  let _watcher = on_change(&channel.dir, move || {
    let scanner = scanner.clone();
    async move { scanner.scan() }
  })?;
  let scanner = channel.clone();
  tokio::spawn(async move {
    let mut every = tokio::time::interval(RESCAN);
    loop {
      every.tick().await;
      scanner.scan();
    }
  });

  // Telegram numbers the updates of each bot apart, so the offset is the bot's own.
  let offset_file = channel.state.join(format!("offset-{}", me.id));
  let mut offset: i64 = fs::read_to_string(&offset_file)
    .ok()
    .and_then(|s| s.trim().parse().ok())
    .unwrap_or(0);
  let mut delay = Duration::from_secs(1);
  loop {
    let updates = match channel.bot.updates(offset, 50).await {
      Ok(updates) => {
        delay = Duration::from_secs(1);
        updates
      }
      Err(telegram::Error::Refused { code: 401, .. }) => {
        return Err(anyhow!("the bot's token is no longer valid"));
      }
      Err(e) => {
        eprintln!("messagent: {e}; trying again in {delay:?}");
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(60));
        continue;
      }
    };
    for update in updates {
      if update.update_id < offset {
        continue;
      }
      offset = update.update_id + 1;
      if let Some(message) = &update.message {
        channel.message(message, false).await;
      }
      if let Some(message) = &update.edited_message {
        channel.message(message, true).await;
      }
      write_private(&offset_file, offset.to_string().as_bytes())?;
    }
  }
}
