import { useEffect, useState } from "react";
import {
  BrandOrbs,
  ConnectivityGraph,
  DimensionalField,
  GradientBeamCta,
} from "@designcodeio/threeui";

const REPO = "https://github.com/dikaofcx/d-agent";
const TELEGRAM = "https://t.me/dikaacode";
const GITHUB_MAIN = "https://github.com/dikaofcx";
const GITHUB_ALT = "https://github.com/obitoGlory";
const BASE = import.meta.env.BASE_URL;
const legal = (page: string) => `${BASE}legal/${page}.html`;

const features = [
  {
    k: "01",
    t: "Sessions that survive",
    d: "Every turn is journaled in SQLite. Crash mid-answer and the next start replays the turn instead of losing it.",
  },
  {
    k: "02",
    t: "Memory, not vibes",
    d: "Facts and preferences live in ~/.d-agent/state.db. A restricted reviewer distils sessions into memory and skills you can inspect and edit.",
  },
  {
    k: "03",
    t: "One loop, four surfaces",
    d: "The TUI, the CLI/REPL, the HTTP gateway and the embeddable library all drive the same Agent with the same tools.",
  },
  {
    k: "04",
    t: "Any provider",
    d: "OpenAI, Anthropic, OpenRouter, self-hosted and custom OpenAI-compatible endpoints. Failures retry down your fallback list.",
  },
  {
    k: "05",
    t: "Tools with brakes",
    d: "Dangerous shell commands need approval. API keys are skipped by serde and redacted from logs. Gateway binds to loopback.",
  },
  {
    k: "06",
    t: "Built to be extended",
    d: "Lifecycle hooks, custom slash commands, toolsets, MCP servers, skills and an HTML session export.",
  },
];

export function App() {
  return (
    <>
      <Nav />
      <main id="main">
        <Hero />
        <Ticker />
        <Features />
        <Surfaces />
        <Gateway />
        <Install />
        <Claims />
      </main>
      <Footer />
    </>
  );
}

function Nav() {
  const [open, setOpen] = useState(false);
  useEffect(() => {
    document.body.classList.toggle("nav-open", open);
    return () => document.body.classList.remove("nav-open");
  }, [open]);
  return (
    <header className="nav">
      <a className="brand" href="#top" aria-label="D Agent home">
        <span className="brand-mark" aria-hidden="true">
          D
        </span>
        <span className="brand-name">D/AGENT</span>
      </a>
      <button
        className="nav-toggle"
        aria-expanded={open}
        aria-controls="nav-menu"
        onClick={() => setOpen((v) => !v)}
      >
        {open ? "Close" : "Menu"}
      </button>
      <nav id="nav-menu" className="nav-links" aria-label="Primary">
        <a href="#features">Features</a>
        <a href="#surfaces">Surfaces</a>
        <a href="#gateway">Gateway</a>
        <a href="#install">Install</a>
        <a href="#claims">Facts</a>
        <a href={REPO} rel="noreferrer">
          GitHub ↗
        </a>
      </nav>
    </header>
  );
}

function Hero() {
  return (
    <section className="hero" id="top">
      <div className="hero-field" aria-hidden="true">
        <DimensionalField mode="dark" saturation={0.7} brightness={0.9} hue={0} />
      </div>
      <div className="hero-grid">
        <div className="hero-copy">
          <p className="eyebrow">
            <span className="dot" aria-hidden="true" /> Rust · MIT · solo-built
          </p>
          <h1>
            THE AGENT
            <br />
            THAT LIVES IN
            <br />
            <span className="accent">YOUR TERMINAL.</span>
          </h1>
          <p className="lede">
            A self-improving coding agent: full-screen TUI, OpenAI-compatible
            gateway, persistent memory and one static binary. No account. No
            telemetry. No team behind it.
          </p>
          <div className="hero-actions">
            <a className="btn btn-solid" href="#install">
              Install in one command
            </a>
            <a className="btn btn-ghost" href={REPO} rel="noreferrer">
              Read the source ↗
            </a>
          </div>
          <dl className="hero-stats">
            <div>
              <dt>Binary</dt>
              <dd>1</dd>
            </div>
            <div>
              <dt>Accounts</dt>
              <dd>0</dd>
            </div>
            <div>
              <dt>Telemetry</dt>
              <dd>0</dd>
            </div>
            <div>
              <dt>License</dt>
              <dd>MIT</dd>
            </div>
          </dl>
        </div>
        <div className="hero-terminal">
          <div className="terminal-bar">
            <span className="terminal-orb">
              <BrandOrbs variant="github" size="small" mode="dark" speed={0.8} />
            </span>
            <span>d-agent · zsh</span>
            <span className="terminal-dots" aria-hidden="true">
              ● ● ●
            </span>
          </div>
          <pre aria-label="Real d-agent help output">
            <code>{`$ d-agent --help

D Agent learns from every session:
curated memory, progressive skills,
full-text session history, and a
post-turn learning review.

Commands:
  chat       REPL or one-shot prompt
  run        one prompt, then exit
  sessions   list, inspect, delete
  memory     inspect or edit
  skills     list, inspect, archive
  gateway    OpenAI-compatible HTTP
  report     self-contained HTML
  mcp        MCP stdio servers
  doctor     config, db, credentials
  refine     force a learning review

$ d-agent sessions list
$ d-agent gateway --port 8642`}</code>
          </pre>
          <p className="terminal-note">Real `--help` output, trimmed. Nothing simulated.</p>
        </div>
      </div>
    </section>
  );
}

function Ticker() {
  const line = [
    "TUI",
    "CLI",
    "GATEWAY",
    "LIBRARY",
    "SQLITE MEMORY",
    "MCP",
    "HOOKS",
    "SKILLS",
    "SSE STREAMING",
    "MIT",
  ];
  return (
    <div className="ticker" aria-hidden="true">
      <div className="ticker-track">
        {[0, 1].map((n) => (
          <span key={n}>
            {line.map((word) => (
              <span key={word}>
                {word} <i>✦</i>{" "}
              </span>
            ))}
          </span>
        ))}
      </div>
    </div>
  );
}

function Features() {
  return (
    <section className="section" id="features">
      <SectionHead
        no="01"
        kicker="What is in the box"
        title="Small binary. Long memory."
      />
      <div className="feature-grid">
        {features.map((f) => (
          <article className="feature" key={f.k}>
            <span className="feature-k">{f.k}</span>
            <h3>{f.t}</h3>
            <p>{f.d}</p>
          </article>
        ))}
      </div>
      <p className="footnote">
        Every claim on this page maps to a file in the repository.{" "}
        <a href="#claims">See the evidence table ↓</a>
      </p>
    </section>
  );
}

function SectionHead({
  no,
  kicker,
  title,
}: {
  no: string;
  kicker: string;
  title: string;
}) {
  return (
    <div className="section-head">
      <span className="section-no">{no}</span>
      <div>
        <p className="kicker">{kicker}</p>
        <h2>{title}</h2>
      </div>
    </div>
  );
}

function Surfaces() {
  const rows = [
    ["TUI", "d-agent", "Full-screen ratatui editor, transcript and tool log"],
    ["CLI", "d-agent chat · run", "Scriptable REPL and one-shot runs"],
    ["Gateway", "d-agent gateway", "OpenAI-compatible HTTP + SSE on loopback"],
    ["Library", "d_agent::Agent", "Embed the same loop in another Rust service"],
  ];
  return (
    <section className="section split" id="surfaces">
      <SectionHead no="02" kicker="One engine" title="Four ways in. The same agent." />
      <div className="surface-wrap">
        <div className="surface-rows">
          {rows.map(([name, cmd, desc]) => (
            <div className="surface-row" key={name}>
              <span className="surface-name">{name}</span>
              <code>{cmd}</code>
              <span className="surface-desc">{desc}</span>
            </div>
          ))}
        </div>
        <div className="surface-graph" aria-hidden="true">
          <ConnectivityGraph mode="dark" density={1.1} speed={0.6} />
        </div>
      </div>
      <p className="footnote">
        Sessions, tools and the learning loop are shared. Switching surface
        does not switch agents.
      </p>
    </section>
  );
}

function Gateway() {
  return (
    <section className="section" id="gateway">
      <SectionHead
        no="03"
        kicker="Local by default"
        title="An API that never leaves your machine."
      />
      <div className="gateway-grid">
        <div>
          <p>
            Point any OpenAI client at the gateway and the agent answers with
            its own tools, session store and approval mode. Bind is{" "}
            <code>127.0.0.1</code>. A token is required the moment you expose it.
          </p>
          <ul className="check-list">
            <li>
              <code>GET /v1/models</code> model list
            </li>
            <li>
              <code>POST /v1/chat/completions</code> chat or SSE stream
            </li>
            <li>
              <code>GET /v1/sessions</code> session list and detail
            </li>
            <li>
              <code>GET /metrics</code> counters, errors, inflight
            </li>
            <li>
              <code>GET /health</code> unauthenticated probe
            </li>
          </ul>
        </div>
        <pre className="code-card" aria-label="Gateway example">
          <code>{`# loopback, token from the environment
export D_AGENT_GATEWAY_TOKEN=$(openssl rand -hex 24)
d-agent gateway --port 8642

# any OpenAI-compatible client
curl http://127.0.0.1:8642/v1/models \\
  -H "Authorization: Bearer $D_AGENT_GATEWAY_TOKEN"`}</code>
        </pre>
      </div>
    </section>
  );
}

function Install() {
  const [copied, setCopied] = useState(false);
  const cmd = "git clone https://github.com/dikaofcx/d-agent\ncd d-agent\ncargo build --release --locked\n./target/release/d-agent";
  const copy = async () => {
    await navigator.clipboard.writeText(cmd);
    setCopied(true);
    window.setTimeout(() => setCopied(false), 1800);
  };
  return (
    <section className="section install" id="install">
      <SectionHead no="04" kicker="No installer service" title="Clone. Build. Run." />
      <div className="install-grid">
        <div>
          <p>
            Needs Rust 1.85 or newer. No runtime, no daemon, no account. State
            lives under <code>~/.d-agent</code> and can be deleted with one
            command.
          </p>
          <ol className="steps">
            <li>
              <span>Set a provider key</span>
              <code>OPENAI_API_KEY</code> or <code>ANTHROPIC_API_KEY</code>, or
              point the config at a local OpenAI-compatible server.
            </li>
            <li>
              <span>Start the TUI</span>
              <code>d-agent</code> — or <code>d-agent chat</code> for a plain REPL.
            </li>
            <li>
              <span>Inspect or wipe</span>
              <code>d-agent sessions list</code>, <code>d-agent config show</code>,
              then <code>rm -rf ~/.d-agent</code>.
            </li>
          </ol>
        </div>
        <div className="install-code">
          <div className="code-bar">
            <span>bash</span>
            <button onClick={copy} aria-live="polite">
              {copied ? "Copied" : "Copy"}
            </button>
          </div>
          <pre>
            <code>{cmd}</code>
          </pre>
          <div className="cta-field" aria-hidden="true">
            <GradientBeamCta mode="dark" hue={74} saturation={1.2} />
          </div>
        </div>
      </div>
    </section>
  );
}

const claims = [
  ["One static binary", "Cargo.toml, src/main.rs"],
  ["No account, no telemetry", "src/ — no analytics client or auth flow"],
  ["Local state only", "src/paths.rs → ~/.d-agent"],
  ["Gateway binds loopback", "src/gateway.rs, docs/GATEWAY.md"],
  ["Dangerous commands gated", "src/tools/shell.rs, approval_mode"],
  ["MIT license", "LICENSE"],
  ["Third-party notices", "THIRD_PARTY_LICENSES.md"],
];

function Claims() {
  return (
    <section className="section claims" id="claims">
      <SectionHead no="05" kicker="Policies and proof" title="Nothing hidden behind the pitch." />
      <p className="claims-lede">
        Read the terms, the privacy policy and the data-request path before you
        run anything. They describe exactly what the code does.
      </p>
      <div className="claims-grid">
        <div className="table-wrap">
          <table>
            <caption>Claim → evidence in the repository</caption>
            <thead>
              <tr>
                <th scope="col">Claim</th>
                <th scope="col">Where to check</th>
              </tr>
            </thead>
            <tbody>
              {claims.map(([c, w]) => (
                <tr key={c}>
                  <td>{c}</td>
                  <td>
                    <code>{w}</code>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
        <nav className="legal-links" aria-label="Policies">
          <a href={legal("privacy")}>Privacy ↗</a>
          <a href={legal("terms")}>Terms ↗</a>
          <a href={legal("refunds")}>Refunds ↗</a>
          <a href={legal("cookies")}>Cookies ↗</a>
          <a href={legal("accessibility")}>Accessibility ↗</a>
          <a href={legal("data-requests")}>Data requests ↗</a>
        </nav>
      </div>
    </section>
  );
}

function Footer() {
  return (
    <footer className="footer">
      <div className="footer-top">
        <p className="footer-big">
          Built by one person, <span className="accent">not a company.</span>
        </p>
        <div className="footer-links">
          <a href={TELEGRAM} rel="noreferrer">
            Telegram @dikaacode ↗
          </a>
          <a href={GITHUB_MAIN} rel="noreferrer">
            GitHub @dikaofcx ↗
          </a>
          <a href={GITHUB_ALT} rel="noreferrer">
            GitHub @obitoGlory ↗
          </a>
          <a href={REPO} rel="noreferrer">
            Source ↗
          </a>
        </div>
      </div>
      <div className="footer-bottom">
        <span>D Agent contributors · MIT · 2026</span>
        <span>No cookies. No trackers. No analytics.</span>
        <a href={legal("data-requests") + "#unsubscribe"}>Unsubscribe</a>
      </div>
    </footer>
  );
}
