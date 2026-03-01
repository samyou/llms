use anyhow::{Context, Result, anyhow};
use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use futures_util::StreamExt;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue};
use reqwest_eventsource::{Event, EventSource};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Provider {
    Openai,
    Gemini,
    Claude,
}

impl Provider {
    fn as_str(self) -> &'static str {
        match self {
            Self::Openai => "openai",
            Self::Gemini => "gemini",
            Self::Claude => "claude",
        }
    }

    fn env_var(self) -> &'static str {
        match self {
            Self::Openai => "OPENAI_API_KEY",
            Self::Gemini => "GEMINI_API_KEY",
            Self::Claude => "ANTHROPIC_API_KEY",
        }
    }

    fn default_model(self) -> &'static str {
        match self {
            Self::Openai => "gpt-5",
            Self::Gemini => "gemini-2.0-flash",
            Self::Claude => "claude-opus-4-6",
        }
    }
}

#[derive(Parser, Debug)]
#[command(name = "llms")]
struct Args {
    #[command(subcommand)]
    command: Option<Command>,

    /// openai | gemini | claude
    #[arg(long, value_enum, default_value_t = Provider::Openai)]
    provider: Provider,

    /// Model name (provider-specific). Examples:
    /// openai: gpt-5
    /// gemini: gemini-2.0-flash (or gemini-2.5-flash, etc.)
    /// claude: claude-opus-4-6
    #[arg(long)]
    model: Option<String>,

    /// Prompt text. If omitted, reads from STDIN.
    #[arg(long)]
    prompt: Option<String>,
}

#[derive(Subcommand, Debug)]
enum Command {
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
}

#[derive(Subcommand, Debug)]
enum ConfigCommand {
    Set { provider: Provider, value: String },
    Get { provider: Provider },
    List,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();

    if let Some(Command::Config { command }) = args.command {
        return handle_config(command);
    }

    if args.prompt.is_none() && io::stdin().is_terminal() {
        let mut cmd = Args::command();
        cmd.print_help()?;
        println!("\n\nNo prompt provided. Use --prompt or pipe via stdin.");
        return Ok(());
    }

    let prompt = match args.prompt {
        Some(p) => p,
        None => {
            let mut buf = String::new();
            io::stdin().read_to_string(&mut buf)?;
            let p = buf.trim().to_string();
            if p.is_empty() {
                return Err(anyhow!(
                    "No prompt provided. Use --prompt or pipe via stdin."
                ));
            }
            p
        }
    };

    let model = args
        .model
        .unwrap_or_else(|| args.provider.default_model().to_string());

    match args.provider {
        Provider::Openai => stream_openai(model, &prompt).await,
        Provider::Gemini => stream_gemini(model, &prompt).await,
        Provider::Claude => stream_claude(model, &prompt).await,
    }
}

fn handle_config(command: ConfigCommand) -> Result<()> {
    match command {
        ConfigCommand::Set { provider, value } => {
            let mut config = load_config()?;
            config.insert(provider.as_str().to_string(), value);
            save_config(&config)?;
            println!("Saved key for {}", provider.as_str());
            Ok(())
        }
        ConfigCommand::Get { provider } => {
            let config = load_config()?;
            let value = config
                .get(provider.as_str())
                .ok_or_else(|| anyhow!("No key configured for {}", provider.as_str()))?;
            println!("{value}");
            Ok(())
        }
        ConfigCommand::List => {
            let config = load_config()?;
            if config.is_empty() {
                println!("No configured providers");
                return Ok(());
            }

            for (provider, value) in config {
                println!("{provider}\t{value}");
            }
            Ok(())
        }
    }
}

fn config_path() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").context("Could not determine home directory")?;
    Ok(PathBuf::from(home).join(".llms").join("config.json"))
}

fn load_config() -> Result<BTreeMap<String, String>> {
    let path = config_path()?;
    if !path.exists() {
        return Ok(BTreeMap::new());
    }

    let raw = fs::read_to_string(&path)
        .with_context(|| format!("Failed to read config file at {}", path.display()))?;
    if raw.trim().is_empty() {
        return Ok(BTreeMap::new());
    }

    serde_json::from_str(&raw)
        .with_context(|| format!("Failed to parse config file at {}", path.display()))
}

fn save_config(config: &BTreeMap<String, String>) -> Result<()> {
    let path = config_path()?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create {}", parent.display()))?;
    }

    let data = serde_json::to_string_pretty(config)?;
    fs::write(&path, format!("{data}\n"))
        .with_context(|| format!("Failed to write config file at {}", path.display()))
}

fn api_key(provider: Provider) -> Result<String> {
    if let Ok(value) = std::env::var(provider.env_var()) {
        if !value.trim().is_empty() {
            return Ok(value);
        }
    }

    let config = load_config()?;
    config.get(provider.as_str()).cloned().ok_or_else(|| {
        anyhow!(
            "Missing API key for {}. Set {} or run `llms config set {} <key>`",
            provider.as_str(),
            provider.env_var(),
            provider.as_str()
        )
    })
}

fn flush_stdout() -> Result<()> {
    io::stdout().flush()?;
    Ok(())
}

async fn stream_openai(model: String, prompt: &str) -> Result<()> {
    // OpenAI streaming uses semantic SSE events; key ones include:
    // response.created, response.output_text.delta, response.completed, error. :contentReference[oaicite:0]{index=0}
    let key = api_key(Provider::Openai)?;

    let client = reqwest::Client::new();
    let mut headers = HeaderMap::new();
    headers.insert(
        AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {key}"))?,
    );
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));

    let body = json!({
        "model": model,
        "input": [{"role":"user","content": prompt}],
        "stream": true
    });

    let req = client
        .post("https://api.openai.com/v1/responses")
        .headers(headers)
        .json(&body);

    let mut es = EventSource::new(req).context("failed to start OpenAI SSE")?;

    while let Some(ev) = es.next().await {
        match ev {
            Ok(Event::Message(msg)) => {
                let v: Value = serde_json::from_str(&msg.data)?;
                let t = v.get("type").and_then(|x| x.as_str()).unwrap_or("");

                if t == "response.output_text.delta" {
                    if let Some(delta) = v.get("delta").and_then(|x| x.as_str()) {
                        print!("{delta}");
                        flush_stdout()?;
                    }
                } else if t == "response.completed" {
                    break;
                } else if t == "error" {
                    eprintln!("\nOpenAI error event: {v}");
                    break;
                }
            }
            Ok(Event::Open) => {}
            Err(reqwest_eventsource::Error::StreamEnded) => break,
            Err(e) => return Err(anyhow!("OpenAI SSE error: {e}")),
        }
    }

    println!();
    Ok(())
}

async fn stream_gemini(model: String, prompt: &str) -> Result<()> {
    // Gemini streaming endpoint (SSE) is models:streamGenerateContent with alt=sse. :contentReference[oaicite:1]{index=1}
    let key = api_key(Provider::Gemini)?;

    let url = format!(
        "https://generativelanguage.googleapis.com/v1beta/models/{}:streamGenerateContent?alt=sse&key={}",
        model, key
    );

    let client = reqwest::Client::new();
    let body = json!({
        "contents": [{
            "role": "user",
            "parts": [{"text": prompt}]
        }]
    });

    let req = client
        .post(url)
        .header(CONTENT_TYPE, "application/json")
        .json(&body);

    let mut es = EventSource::new(req).context("failed to start Gemini SSE")?;

    while let Some(ev) = es.next().await {
        match ev {
            Ok(Event::Message(msg)) => {
                let v: Value = serde_json::from_str(&msg.data)?;
                // Each SSE message is a GenerateContentResponse instance. :contentReference[oaicite:2]{index=2}
                // Print the streamed text chunk if present:
                if let Some(text) = v
                    .pointer("/candidates/0/content/parts/0/text")
                    .and_then(|x| x.as_str())
                {
                    print!("{text}");
                    flush_stdout()?;
                }
            }
            Ok(Event::Open) => {}
            Err(reqwest_eventsource::Error::StreamEnded) => break,
            Err(e) => return Err(anyhow!("Gemini SSE error: {e}")),
        }
    }

    println!();
    Ok(())
}

async fn stream_claude(model: String, prompt: &str) -> Result<()> {
    // Claude streaming uses SSE with event flow; text chunks arrive in content_block_delta
    // with delta.type == text_delta. :contentReference[oaicite:3]{index=3}
    let key = api_key(Provider::Claude)?;

    let client = reqwest::Client::new();
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert("x-api-key", HeaderValue::from_str(&key)?);
    headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01")); // :contentReference[oaicite:4]{index=4}

    let body = json!({
        "model": model,
        "max_tokens": 1024,
        "stream": true,
        "messages": [{"role":"user","content": prompt}]
    });

    let req = client
        .post("https://api.anthropic.com/v1/messages")
        .headers(headers)
        .json(&body);

    let mut es = EventSource::new(req).context("failed to start Claude SSE")?;

    while let Some(ev) = es.next().await {
        match ev {
            Ok(Event::Message(msg)) => {
                let v: Value = serde_json::from_str(&msg.data)?;
                let t = v.get("type").and_then(|x| x.as_str()).unwrap_or("");

                if t == "content_block_delta" {
                    let delta_type = v
                        .pointer("/delta/type")
                        .and_then(|x| x.as_str())
                        .unwrap_or("");
                    if delta_type == "text_delta" {
                        if let Some(text) = v.pointer("/delta/text").and_then(|x| x.as_str()) {
                            print!("{text}");
                            flush_stdout()?;
                        }
                    }
                } else if t == "message_stop" {
                    break;
                } else if t == "error" {
                    eprintln!("\nClaude error event: {v}");
                    break;
                }
            }
            Ok(Event::Open) => {}
            Err(reqwest_eventsource::Error::StreamEnded) => break,
            Err(e) => return Err(anyhow!("Claude SSE error: {e}")),
        }
    }

    println!();
    Ok(())
}
