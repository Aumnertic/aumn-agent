use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::shell_lexer::{
    RedirectKind, ShellLexError, ShellLexer, ShellToken, ShellWord, WordFragment,
};

/// Syntax errors produced while building a `ShellProgram` AST.
#[derive(Debug, Error, Clone, PartialEq, Eq, Serialize)]
pub enum ShellParseError {
    #[error(transparent)]
    Lex(#[from] ShellLexError),

    #[error("unexpected shell token: {0}")]
    UnexpectedToken(String),

    #[error("missing target path or descriptor after redirection operator")]
    MissingRedirectTarget,

    #[error("unclosed subshell `(` or compound block `{expected}`")]
    UnclosedBlock { expected: &'static str },

    #[error("maximum nested subshell/command-substitution depth ({max_depth}) exceeded")]
    RecursionLimitExceeded { max_depth: usize },
}

/// Top-level parsed shell script or command line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellProgram {
    pub items: Vec<CommandListItem>,
}

/// Sequential (`;`, `\n`) or asynchronous (`&`) command chain entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandListItem {
    pub chain: AndOrChain,
    pub background: bool,
}

/// Short-circuit logical chain `cmd1 && cmd2 || cmd3`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AndOrChain {
    pub first: Pipeline,
    pub rest: Vec<(LogicalConnector, Pipeline)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LogicalConnector {
    And,
    Or,
}

/// Pipeline `cmd1 | cmd2 | cmd3` (with optional `!` exit-code negation).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pipeline {
    pub negated: bool,
    pub commands: Vec<ShellCommand>,
    pub pipe_stderr: bool,
}

/// Parsed I/O redirection attached to a command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IoRedirection {
    pub fd: Option<u32>,
    pub kind: RedirectKind,
    pub target: ShellWord,
}

/// Environment variable assignment `KEY=VAL` prefixing or standing alone in a simple command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvAssignment {
    pub name: String,
    pub value: String,
    pub word: ShellWord,
}

/// Simple command invocation `FOO=1 curl -fsSL https://... > out.sh`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimpleCommand {
    pub env_assignments: Vec<EnvAssignment>,
    pub argv: Vec<ShellWord>,
    pub redirections: Vec<IoRedirection>,
    pub nested_substitutions: Vec<ShellProgram>,
}

impl SimpleCommand {
    pub fn program_name(&self) -> Option<String> {
        let first = self.argv.first()?.static_text();
        let basename = first.rsplit('/').next().unwrap_or(&first);
        Some(basename.to_string())
    }

    pub fn raw_program(&self) -> Option<String> {
        self.argv.first().map(ShellWord::static_text)
    }

    pub fn args_static(&self) -> Vec<String> {
        self.argv.iter().skip(1).map(ShellWord::static_text).collect()
    }
}

/// Structural AST node for simple and compound shell commands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ShellCommand {
    Simple(SimpleCommand),
    Subshell {
        body: ShellProgram,
        redirections: Vec<IoRedirection>,
    },
    BraceGroup {
        body: ShellProgram,
        redirections: Vec<IoRedirection>,
    },
    FunctionDef {
        name: String,
        body: Box<ShellCommand>,
    },
}

/// Recursive-descent shell command parser that also parses nested `$(...)`, `` `...` ``, and `<(...)` commands.
pub struct ShellParser {
    tokens: Vec<ShellToken>,
    cursor: usize,
    depth: usize,
}

impl ShellParser {
    pub const MAX_DEPTH: usize = 12;

    pub fn parse(source: &str) -> Result<ShellProgram, ShellParseError> {
        Self::parse_with_depth(source, 0)
    }

    fn parse_with_depth(source: &str, depth: usize) -> Result<ShellProgram, ShellParseError> {
        if depth > Self::MAX_DEPTH {
            return Err(ShellParseError::RecursionLimitExceeded {
                max_depth: Self::MAX_DEPTH,
            });
        }
        let tokens = ShellLexer::tokenize(source)?;
        let mut parser = Self {
            tokens,
            cursor: 0,
            depth,
        };
        let prog = parser.parse_program(&[])?;
        if let Some(rem) = parser.peek() {
            return Err(ShellParseError::UnexpectedToken(format!("{rem:?}")));
        }
        Ok(prog)
    }

    fn peek(&self) -> Option<&ShellToken> {
        self.tokens.get(self.cursor)
    }

    fn peek_second(&self) -> Option<&ShellToken> {
        self.tokens.get(self.cursor + 1)
    }

    fn advance(&mut self) -> Option<ShellToken> {
        let tok = self.tokens.get(self.cursor).cloned()?;
        self.cursor += 1;
        Some(tok)
    }

    fn skip_newlines_and_semis(&mut self) {
        while matches!(
            self.peek(),
            Some(ShellToken::Newline | ShellToken::Semicolon)
        ) {
            self.advance();
        }
    }

    fn parse_program(&mut self, stop_words: &[&str]) -> Result<ShellProgram, ShellParseError> {
        let mut items = Vec::new();
        loop {
            self.skip_newlines_and_semis();
            let Some(tok) = self.peek() else {
                break;
            };
            if matches!(tok, ShellToken::RParen) {
                break;
            }
            if let ShellToken::Word(w) = tok
                && stop_words.contains(&w.static_text().as_str())
            {
                break;
            }
            let chain = self.parse_and_or()?;
            let mut background = false;
            match self.peek() {
                Some(ShellToken::Background) => {
                    self.advance();
                    background = true;
                }
                Some(ShellToken::Semicolon | ShellToken::Newline) => {
                    self.advance();
                }
                _ => {}
            }
            items.push(CommandListItem { chain, background });
        }
        Ok(ShellProgram { items })
    }

    fn parse_and_or(&mut self) -> Result<AndOrChain, ShellParseError> {
        let first = self.parse_pipeline()?;
        let mut rest = Vec::new();
        loop {
            let connector = match self.peek() {
                Some(ShellToken::AndIf) => LogicalConnector::And,
                Some(ShellToken::OrIf) => LogicalConnector::Or,
                _ => break,
            };
            self.advance();
            while matches!(self.peek(), Some(ShellToken::Newline)) {
                self.advance();
            }
            let next_pipe = self.parse_pipeline()?;
            rest.push((connector, next_pipe));
        }
        Ok(AndOrChain { first, rest })
    }

    fn parse_pipeline(&mut self) -> Result<Pipeline, ShellParseError> {
        let mut negated = false;
        if let Some(ShellToken::Word(w)) = self.peek()
            && w.raw == "!"
        {
            self.advance();
            negated = true;
        }

        let first_cmd = self.parse_command()?;
        let mut commands = vec![first_cmd];
        let mut pipe_stderr = false;

        while matches!(self.peek(), Some(ShellToken::Pipe | ShellToken::PipeStderr)) {
            if matches!(self.advance(), Some(ShellToken::PipeStderr)) {
                pipe_stderr = true;
            }
            while matches!(self.peek(), Some(ShellToken::Newline)) {
                self.advance();
            }
            commands.push(self.parse_command()?);
        }

        Ok(Pipeline {
            negated,
            commands,
            pipe_stderr,
        })
    }

    fn parse_command(&mut self) -> Result<ShellCommand, ShellParseError> {
        if matches!(self.peek(), Some(ShellToken::LParen)) {
            self.advance();
            let body = self.parse_program(&[])?;
            if !matches!(self.advance(), Some(ShellToken::RParen)) {
                return Err(ShellParseError::UnclosedBlock { expected: ")" });
            }
            let redirections = self.parse_trailing_redirections()?;
            return Ok(ShellCommand::Subshell { body, redirections });
        }

        if let Some(ShellToken::Word(w)) = self.peek()
            && w.raw == "{"
        {
            self.advance();
            let body = self.parse_program(&["}"])?;
            let closed = matches!(self.peek(), Some(ShellToken::Word(cw)) if cw.raw == "}");
            if !closed {
                return Err(ShellParseError::UnclosedBlock { expected: "}" });
            }
            self.advance();
            let redirections = self.parse_trailing_redirections()?;
            return Ok(ShellCommand::BraceGroup { body, redirections });
        }

        // Shell function definition `fname() { ... }` (including fork-bomb `:(){ :|:& };:`)
        if let (Some(ShellToken::Word(name_word)), Some(ShellToken::LParen)) =
            (self.peek(), self.peek_second())
            && matches!(self.tokens.get(self.cursor + 2), Some(ShellToken::RParen))
        {
            let fn_name = name_word.static_text();
            self.cursor += 3;
            while matches!(self.peek(), Some(ShellToken::Newline)) {
                self.advance();
            }
            let body = self.parse_command()?;
            return Ok(ShellCommand::FunctionDef {
                name: fn_name,
                body: Box::new(body),
            });
        }

        self.parse_simple_command()
    }

    fn parse_simple_command(&mut self) -> Result<ShellCommand, ShellParseError> {
        let mut env_assignments = Vec::new();
        let mut argv = Vec::new();
        let mut redirections = Vec::new();
        let mut nested_substitutions = Vec::new();

        loop {
            match self.peek() {
                Some(ShellToken::Redirect { .. }) => {
                    let Some(ShellToken::Redirect { fd, kind }) = self.advance() else {
                        unreachable!()
                    };
                    let Some(ShellToken::Word(target)) = self.advance() else {
                        return Err(ShellParseError::MissingRedirectTarget);
                    };
                    self.extract_word_substitutions(&target, &mut nested_substitutions)?;
                    redirections.push(IoRedirection { fd, kind, target });
                }
                Some(ShellToken::ProcessSub { .. }) => {
                    let Some(ShellToken::ProcessSub { is_input, command }) = self.advance() else {
                        unreachable!()
                    };
                    let sub_prog = Self::parse_with_depth(&command, self.depth + 1)?;
                    nested_substitutions.push(sub_prog);
                    let synthetic = if is_input {
                        format!("<({command})")
                    } else {
                        format!(">({command})")
                    };
                    argv.push(ShellWord {
                        raw: synthetic.clone(),
                        fragments: vec![WordFragment::Unquoted(synthetic)],
                        start: 0,
                        end: 0,
                    });
                }
                Some(ShellToken::Word(w)) => {
                    if argv.is_empty() && w.raw == "}" {
                        break;
                    }
                    let Some(ShellToken::Word(word)) = self.advance() else {
                        unreachable!()
                    };
                    self.extract_word_substitutions(&word, &mut nested_substitutions)?;
                    if argv.is_empty()
                        && let Some((name, value)) = word.split_env_assignment()
                    {
                        env_assignments.push(EnvAssignment { name, value, word });
                    } else {
                        argv.push(word);
                    }
                }
                _ => break,
            }
        }

        if env_assignments.is_empty() && argv.is_empty() && redirections.is_empty() {
            return Err(ShellParseError::UnexpectedToken(format!(
                "{:?}",
                self.peek()
            )));
        }

        Ok(ShellCommand::Simple(SimpleCommand {
            env_assignments,
            argv,
            redirections,
            nested_substitutions,
        }))
    }

    fn parse_trailing_redirections(&mut self) -> Result<Vec<IoRedirection>, ShellParseError> {
        let mut out = Vec::new();
        while matches!(self.peek(), Some(ShellToken::Redirect { .. })) {
            let Some(ShellToken::Redirect { fd, kind }) = self.advance() else {
                unreachable!()
            };
            let Some(ShellToken::Word(target)) = self.advance() else {
                return Err(ShellParseError::MissingRedirectTarget);
            };
            out.push(IoRedirection { fd, kind, target });
        }
        Ok(out)
    }

    fn extract_word_substitutions(
        &self,
        word: &ShellWord,
        nested: &mut Vec<ShellProgram>,
    ) -> Result<(), ShellParseError> {
        for frag in &word.fragments {
            if let WordFragment::CommandSubstitution { command, .. } = frag {
                let parsed = Self::parse_with_depth(command, self.depth + 1)?;
                nested.push(parsed);
            }
        }
        Ok(())
    }
}

impl ShellProgram {
    /// Collects all `SimpleCommand` nodes recursively across pipelines, subshells, functions, and `$(...)` substitutions.
    pub fn collect_simple_commands<'a>(&'a self, out: &mut Vec<&'a SimpleCommand>) {
        for item in &self.items {
            collect_pipeline_commands(&item.chain.first, out);
            for (_, pipe) in &item.chain.rest {
                collect_pipeline_commands(pipe, out);
            }
        }
    }

    /// Collects every `Pipeline` node across the AST (including nested subshells and command substitutions).
    pub fn collect_pipelines<'a>(&'a self, out: &mut Vec<&'a Pipeline>) {
        for item in &self.items {
            collect_pipeline_tree(&item.chain.first, out);
            for (_, pipe) in &item.chain.rest {
                collect_pipeline_tree(pipe, out);
            }
        }
    }
}

fn collect_pipeline_commands<'a>(pipe: &'a Pipeline, out: &mut Vec<&'a SimpleCommand>) {
    for cmd in &pipe.commands {
        collect_cmd_simple(cmd, out);
    }
}

fn collect_cmd_simple<'a>(cmd: &'a ShellCommand, out: &mut Vec<&'a SimpleCommand>) {
    match cmd {
        ShellCommand::Simple(simple) => {
            out.push(simple);
            for sub in &simple.nested_substitutions {
                sub.collect_simple_commands(out);
            }
        }
        ShellCommand::Subshell { body, .. } | ShellCommand::BraceGroup { body, .. } => {
            body.collect_simple_commands(out);
        }
        ShellCommand::FunctionDef { body, .. } => {
            collect_cmd_simple(body, out);
        }
    }
}

fn collect_pipeline_tree<'a>(pipe: &'a Pipeline, out: &mut Vec<&'a Pipeline>) {
    out.push(pipe);
    for cmd in &pipe.commands {
        match cmd {
            ShellCommand::Simple(simple) => {
                for sub in &simple.nested_substitutions {
                    sub.collect_pipelines(out);
                }
            }
            ShellCommand::Subshell { body, .. } | ShellCommand::BraceGroup { body, .. } => {
                body.collect_pipelines(out);
            }
            ShellCommand::FunctionDef { body, .. } => {
                if let ShellCommand::BraceGroup { body: b, .. }
                | ShellCommand::Subshell { body: b, .. } = body.as_ref()
                {
                    b.collect_pipelines(out);
                }
            }
        }
    }
}
