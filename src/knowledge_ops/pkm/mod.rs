//! Obsidian/Logseq-Compatible Second-Brain PKM Graph & Map-of-Content Core.
//!
//! Provides YAML frontmatter + `[[wikilink]]` + `#tag` + `^block-id` Markdown
//! parsing (`markdown_parser`), bidirectional backlink & PageRank/HITS topology
//! analysis (`vault_graph`), and weighted label-propagation Map-of-Content
//! auto-organization (`moc_organizer`).

pub mod markdown_parser;
pub mod moc_organizer;
pub mod vault_graph;
