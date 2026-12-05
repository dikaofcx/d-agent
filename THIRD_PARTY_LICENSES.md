# Third-party licenses

D Agent is distributed under the MIT License (see `LICENSE`). It depends on
open-source Rust crates whose licenses are listed in their respective
`Cargo.toml` files and can be dumped with `cargo metadata`. The most important
runtime dependencies are:

| Crate | License |
| --- | --- |
| anyhow | MIT OR Apache-2.0 |
| async-trait | MIT OR Apache-2.0 |
| axum | MIT |
| chrono | MIT OR Apache-2.0 |
| clap | MIT OR Apache-2.0 |
| console | MIT |
| crossterm | MIT |
| dirs | MIT OR Apache-2.0 |
| futures | MIT OR Apache-2.0 |
| globset / ignore | MIT OR Apache-2.0 |
| libc (Unix) | MIT OR Apache-2.0 |
| regex | MIT OR Apache-2.0 |
| ratatui | MIT |
| reqwest | MIT OR Apache-2.0 |
| rusqlite (bundled SQLite) | MIT; SQLite is public domain |
| rustyline | MIT |
| serde / serde_json / serde_yaml | MIT OR Apache-2.0 |
| thiserror | MIT OR Apache-2.0 |
| tokio | MIT |
| tower-http | MIT |
| toml | MIT OR Apache-2.0 |
| uuid | Apache-2.0 OR MIT |
| walkdir | MIT OR Apache-2.0 |

SQLite is bundled through `rusqlite` and is in the public domain.
<https://www.sqlite.org/copyright.html>

## NousResearch/hermes-agent

D Agent's learning loop — curated memory, progressive skills, post-turn review,
and the associated review prompt language — is adapted from Hermes Agent. The
upstream project is MIT licensed:

```
MIT License

Copyright (c) 2025 Nous Research

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

No Python source from Hermes Agent is vendored in this repository.
