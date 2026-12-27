//! Reads trained models in the format they are passed around in (safetensors): a list of what is
//! inside, and then nothing but numbers.

use serde::Deserialize;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io;
use std::ops::Range;
use std::os::windows::fs::FileExt;
use std::path::Path;
use std::sync::Arc;

/// How each number is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Bf16,
    F16,
    F32,
}

impl Kind {
    fn bytes(self) -> usize {
        match self {
            Self::Bf16 | Self::F16 => 2,
            Self::F32 => 4,
        }
    }
}

/// One table of numbers. They stay in the file until they are needed.
#[derive(Debug, Clone)]
pub struct Tensor {
    file: Arc<File>,
    at: u64,
    kind: Kind,
    /// Rows come first.
    pub shape: Vec<usize>,
    /// Original tensor key in the safetensors header, before prefix stripping.
    raw_name: String,
}

impl Tensor {
    pub fn len(&self) -> usize {
        self.shape.iter().product()
    }

    /// Some of the numbers, counted from the first one.
    pub fn read(&self, range: Range<usize>) -> io::Result<Vec<f32>> {
        let size = self.kind.bytes();
        let mut bytes = vec![0; range.len() * size];
        read_at(&self.file, &mut bytes, self.at + (range.start * size) as u64)?;
        let halves = bytes.chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]]));
        Ok(match self.kind {
            Kind::Bf16 => halves.map(|half| f32::from_bits(u32::from(half) << 16)).collect(),
            Kind::F16 => halves.map(from_half).collect(),
            Kind::F32 => bytes.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect(),
        })
    }
}

fn read_at(file: &File, mut bytes: &mut [u8], mut at: u64) -> io::Result<()> {
    while !bytes.is_empty() {
        let read = file.seek_read(bytes, at)?;
        if read == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        bytes = &mut bytes[read..];
        at += read as u64;
    }
    Ok(())
}

fn from_half(half: u16) -> f32 {
    let sign = u32::from(half & 0x8000) << 16;
    let (exponent, digits) = (u32::from(half >> 10 & 0x1F), u32::from(half & 0x3FF));
    let size = match exponent {
        0 => digits as f32 / (1 << 24) as f32,
        31 => f32::from_bits(0x7F80_0000 | digits << 13),
        _ => f32::from_bits((exponent + 112) << 23 | digits << 13),
    };
    f32::from_bits(sign | size.to_bits())
}

/// What a tensor is called, without what various tools put in front: `thinker.`, `model.`,
/// `base_model.model.` and so on.
fn short_name(name: &str) -> &str {
    const STARTS: [&str; 4] = ["audio_tower.", "layers.", "embed_tokens.", "lm_head."];

    let start = STARTS.iter().find_map(|start| name.find(start)).or_else(|| {
        // The last word of all, which is also the end of many others.
        name.ends_with("model.norm.weight").then(|| name.len() - "norm.weight".len())
    });
    &name[start.unwrap_or(0)..]
}

/// Everything in the files of one folder.
#[derive(Debug)]
pub struct Weights(HashMap<String, Tensor>);

impl Weights {
    pub fn open(folder: &Path) -> Result<Self, String> {
        let mut tensors = HashMap::new();
        let entries = fs::read_dir(folder).map_err(|e| format!("Can't read {}: {e}", folder.display()))?;
        for path in entries.flatten().map(|entry| entry.path()) {
            if path.extension().is_some_and(|extension| extension == "safetensors") {
                Self::list(&path, &mut tensors).map_err(|e| format!("{} is damaged: {e}", path.display()))?;
            }
        }
        if tensors.is_empty() {
            return Err(format!("There is no model (*.safetensors) in {}", folder.display()));
        }
        Ok(Self(tensors))
    }

    fn list(path: &Path, tensors: &mut HashMap<String, Tensor>) -> io::Result<()> {
        #[derive(Deserialize)]
        struct Entry {
            dtype: String,
            shape: Vec<usize>,
            data_offsets: [u64; 2],
        }
        const LONGEST_LIST: u64 = 100_000_000;

        let file = Arc::new(File::open(path)?);
        let mut length = [0; 8];
        read_at(&file, &mut length, 0)?;
        let length = u64::from_le_bytes(length);
        if length > LONGEST_LIST {
            return Err(io::Error::other("its list of contents makes no sense"));
        }
        let mut list = vec![0; length as usize];
        read_at(&file, &mut list, 8)?;
        let list: HashMap<String, serde_json::Value> = serde_json::from_slice(&list)?;
        let end = file.metadata()?.len();
        for (name, entry) in list {
            let Ok(entry) = serde_json::from_value::<Entry>(entry) else {
                continue; // Remarks about the file itself
            };
            let kind = match entry.dtype.as_str() {
                "BF16" => Kind::Bf16,
                "F16" => Kind::F16,
                "F32" => Kind::F32,
                _ => continue, // Nothing a model is made of
            };
            let tensor = Tensor {
                file: Arc::clone(&file),
                at: 8 + length + entry.data_offsets[0],
                kind,
                shape: entry.shape,
                raw_name: name.clone(),
            };
            if tensor.at + (tensor.len() * kind.bytes()) as u64 > end {
                return Err(io::Error::other("it ends too soon, so the download or copy was cut short"));
            }
            tensors.insert(short_name(&name).to_string(), tensor);
        }
        Ok(())
    }

    pub fn find(&self, name: &str) -> Option<&Tensor> {
        self.0.get(name)
    }

    pub fn get(&self, name: &str) -> Result<&Tensor, String> {
        self.find(name).ok_or_else(|| format!("This is not a whole Qwen3-ASR model: {name} is missing"))
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }
}

/// What training changed about one layer, kept as two narrow tables whose product is added to it.
#[derive(Debug, Clone)]
struct Change {
    /// One row for each of the numbers that go into the layer.
    down: Vec<f32>,
    /// One row for each of the numbers that come out.
    up: Vec<f32>,
    rank: usize,
    scale: f32,
    shape: [usize; 2],
}

/// The result of training only a small part of a model (LoRA).
#[derive(Debug, Default)]
pub struct Adapter {
    changes: HashMap<String, Change>,
    /// Where the model it was trained on used to be.
    pub base: Option<String>,
}

impl Adapter {
    pub fn open(folder: &Path) -> Result<Self, String> {
        #[derive(Deserialize)]
        struct Config {
            peft_type: String,
            lora_alpha: f32,
            base_model_name_or_path: Option<String>,
            #[serde(default, deserialize_with = "deserialize_pattern_map")]
            alpha_pattern: Vec<(String, f32)>,
            #[serde(default)]
            use_rslora: bool,
            #[serde(default)]
            use_dora: bool,
            #[serde(default)]
            fan_in_fan_out: bool,
            modules_to_save: Option<Vec<String>>,
        }
        let path = folder.join("adapter_config.json");
        let config = fs::read(&path).map_err(|e| format!("Can't read {}: {e}", path.display()))?;
        let config: Config =
            serde_json::from_slice(&config).map_err(|e| format!("{} makes no sense: {e}", path.display()))?;
        let saved = config.modules_to_save.is_some_and(|modules| !modules.is_empty());
        if config.peft_type != "LORA" || config.use_dora || config.fan_in_fan_out || saved {
            return Err("This kind of adapter has to be merged with its model where it was trained".to_string());
        }
        let alpha_rules: Vec<(String, Pattern, f32)> = config
            .alpha_pattern
            .into_iter()
            .map(|(pat, alpha)| {
                let compiled = Pattern::compile(&pat)
                    .map_err(|e| format!("Unsupported alpha_pattern '{pat}' in adapter_config.json: {e}"))?;
                Ok((pat, compiled, alpha))
            })
            .collect::<Result<_, String>>()?;

        let weights = Weights::open(folder)?;
        let mut changes = HashMap::new();
        for name in weights.names() {
            let Some((layer, "A.weight" | "A.default.weight")) = name.split_once(".lora_") else {
                if name.contains(".lora_B.") {
                    continue;
                }
                return Err(format!("The adapter has a part that is not known here: {name}"));
            };
            let down = weights.get(name)?;
            let up = weights.get(&name.replace(".lora_A.", ".lora_B."))?;
            let (&[rank, inputs], &[outputs, same_rank]) = (&down.shape[..], &up.shape[..]) else {
                return Err(format!("The adapter changes {layer}, which is not a plain layer"));
            };
            if rank != same_rank || rank == 0 {
                return Err(format!("The two halves of the change to {layer} don't fit together"));
            }
            let peft_layer = peft_module_name(&down.raw_name).unwrap_or(layer);
            let alpha = alpha_rules
                .iter()
                .find(|(raw, compiled, _)| {
                    matches_peft_pattern(raw, compiled, peft_layer)
                        || (peft_layer != layer && matches_peft_pattern(raw, compiled, layer))
                })
                .map_or(config.lora_alpha, |(_, _, alpha)| *alpha);
            let read = |tensor: &Tensor| tensor.read(0..tensor.len()).map_err(|e| format!("Can't read the adapter: {e}"));
            changes.insert(
                format!("{layer}.weight"),
                Change {
                    down: read(down)?,
                    up: read(up)?,
                    rank,
                    scale: alpha / if config.use_rslora { (rank as f32).sqrt() } else { rank as f32 },
                    shape: [outputs, inputs],
                },
            );
        }
        Ok(Self {
            changes,
            base: config.base_model_name_or_path.filter(|path| !path.is_empty()),
        })
    }

    pub fn len(&self) -> usize {
        self.changes.len()
    }

    /// Whether this was trained on the model with these weights.
    pub fn fits(&self, base: &Weights) -> bool {
        self.changes.iter().all(|(name, change)| base.find(name).is_some_and(|layer| layer.shape == change.shape))
    }

    /// Bring some rows of a layer up to date. `rows` starts with row `first`.
    pub fn apply(&self, name: &str, first: usize, rows: &mut [f32]) {
        let Some(change) = self.changes.get(name) else {
            return;
        };
        let inputs = change.shape[1];
        for (row, numbers) in rows.chunks_exact_mut(inputs).enumerate() {
            let up = &change.up[(first + row) * change.rank..][..change.rank];
            for (weight, down) in up.iter().zip(change.down.chunks_exact(inputs)) {
                let weight = weight * change.scale;
                for (number, down) in numbers.iter_mut().zip(down) {
                    *number += weight * down;
                }
            }
        }
    }
}

/// Deserialize a JSON object of `{pattern: value}` while preserving its exact key order.
fn deserialize_pattern_map<'de, D>(deserializer: D) -> Result<Vec<(String, f32)>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct MapVisitor;
    impl<'de> serde::de::Visitor<'de> for MapVisitor {
        type Value = Vec<(String, f32)>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a map of pattern strings to numbers")
        }
        fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::MapAccess<'de>,
        {
            let mut entries = Vec::new();
            while let Some((key, value)) = map.next_entry::<String, f32>()? {
                entries.push((key, value));
            }
            Ok(entries)
        }
    }
    deserializer.deserialize_map(MapVisitor)
}

/// Recover the module path PEFT matches `alpha_pattern` against (e.g. `model.layers.16.self_attn.q_proj`).
fn peft_module_name(raw_tensor_name: &str) -> Option<&str> {
    let (prefix, _) = raw_tensor_name.split_once(".lora_")?;
    let stripped = prefix
        .strip_prefix("base_model.model.")
        .or_else(|| prefix.strip_prefix("base_model."))
        .unwrap_or(prefix);
    Some(stripped)
}

/// Match a PEFT `alpha_pattern` entry the way `peft.utils.other.get_pattern_key` does:
/// either an exact/dot-bounded suffix or a full/suffix regex match.
fn matches_peft_pattern(raw_pattern: &str, compiled: &Pattern, key: &str) -> bool {
    if key.strip_suffix(raw_pattern).is_some_and(|rest| rest.is_empty() || rest.ends_with('.')) {
        return true;
    }
    if compiled.full_match(key) {
        return true;
    }
    if !raw_pattern.starts_with('^') {
        for (idx, ch) in key.char_indices() {
            if ch == '.' && compiled.full_match(&key[idx + 1..]) {
                return true;
            }
        }
    }
    false
}

/// Minimal linear-time Thompson NFA for PEFT regex patterns (`alpha_pattern`).
#[derive(Debug)]
struct Pattern {
    states: Vec<NfaState>,
    start: usize,
    accept: usize,
}

#[derive(Debug, Clone)]
enum NfaState {
    Match(Matcher, usize),
    Split(usize, usize),
    AnchorStart(usize),
    AnchorEnd(usize),
    Accept,
}

#[derive(Debug, Clone)]
enum Matcher {
    Any,
    Literal(char),
    Digit(bool),
    Word(bool),
    Space(bool),
    Class { negated: bool, ranges: Vec<(char, char)> },
}

impl Matcher {
    fn matches(&self, c: char) -> bool {
        match self {
            Self::Any => c != '\n',
            Self::Literal(expected) => c == *expected,
            Self::Digit(neg) => c.is_ascii_digit() ^ neg,
            Self::Word(neg) => (c.is_ascii_alphanumeric() || c == '_') ^ neg,
            Self::Space(neg) => c.is_whitespace() ^ neg,
            Self::Class { negated, ranges } => {
                ranges.iter().any(|&(lo, hi)| (lo..=hi).contains(&c)) ^ negated
            }
        }
    }
}

#[derive(Debug, Clone)]
enum Ast {
    Empty,
    Atom(Matcher),
    AnchorStart,
    AnchorEnd,
    Seq(Vec<Ast>),
    Alt(Vec<Ast>),
    Repeat { inner: Box<Ast>, min: usize, max: Option<usize> },
}

impl Pattern {
    fn compile(src: &str) -> Result<Self, String> {
        let chars: Vec<char> = src.chars().collect();
        let mut parser = RegexParser { chars: &chars, pos: 0 };
        let ast = parser.parse_alt()?;
        if parser.pos != chars.len() {
            return Err(format!("unexpected '{}'", chars[parser.pos]));
        }
        let mut states = Vec::new();
        let (start, end) = emit_ast(&ast, &mut states);
        let accept = states.len();
        states.push(NfaState::Accept);
        patch(&mut states, end, accept);
        Ok(Self { states, start, accept })
    }

    fn full_match(&self, text: &str) -> bool {
        let chars: Vec<char> = text.chars().collect();
        let mut current = vec![false; self.states.len()];
        let mut next = vec![false; self.states.len()];
        self.add_epsilon(self.start, 0, chars.len(), &mut current);
        for (pos, &ch) in chars.iter().enumerate() {
            next.fill(false);
            for state_id in 0..self.states.len() {
                if !current[state_id] {
                    continue;
                }
                if let NfaState::Match(matcher, target) = &self.states[state_id] {
                    if matcher.matches(ch) {
                        self.add_epsilon(*target, pos + 1, chars.len(), &mut next);
                    }
                }
            }
            std::mem::swap(&mut current, &mut next);
        }
        current[self.accept]
    }

    fn add_epsilon(&self, state_id: usize, pos: usize, len: usize, set: &mut [bool]) {
        let mut stack = vec![state_id];
        while let Some(id) = stack.pop() {
            if set[id] {
                continue;
            }
            set[id] = true;
            match &self.states[id] {
                NfaState::Split(a, b) => {
                    stack.push(*a);
                    stack.push(*b);
                }
                NfaState::AnchorStart(target) if pos == 0 => stack.push(*target),
                NfaState::AnchorEnd(target) if pos == len => stack.push(*target),
                _ => {}
            }
        }
    }
}

struct RegexParser<'a> {
    chars: &'a [char],
    pos: usize,
}

impl<'a> RegexParser<'a> {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn next(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += 1;
        Some(ch)
    }

    fn parse_alt(&mut self) -> Result<Ast, String> {
        let mut branches = vec![self.parse_seq()?];
        while self.peek() == Some('|') {
            self.next();
            branches.push(self.parse_seq()?);
        }
        Ok(if branches.len() == 1 { branches.pop().unwrap() } else { Ast::Alt(branches) })
    }

    fn parse_seq(&mut self) -> Result<Ast, String> {
        let mut items = Vec::new();
        while let Some(ch) = self.peek() {
            if ch == ')' || ch == '|' {
                break;
            }
            items.push(self.parse_repeat()?);
        }
        Ok(match items.len() {
            0 => Ast::Empty,
            1 => items.pop().unwrap(),
            _ => Ast::Seq(items),
        })
    }

    fn parse_repeat(&mut self) -> Result<Ast, String> {
        let mut node = self.parse_atom()?;
        loop {
            let (min, max) = match self.peek() {
                Some('*') => {
                    self.next();
                    (0, None)
                }
                Some('+') => {
                    self.next();
                    (1, None)
                }
                Some('?') => {
                    self.next();
                    (0, Some(1))
                }
                Some('{') => self.parse_braces()?,
                _ => break,
            };
            // Lazy modifier '?' has identical full-match language acceptance.
            if self.peek() == Some('?') {
                self.next();
            }
            node = Ast::Repeat { inner: Box::new(node), min, max };
        }
        Ok(node)
    }

    fn parse_braces(&mut self) -> Result<(usize, Option<usize>), String> {
        self.next(); // '{'
        let min = self.parse_uint().ok_or("expected repeat count after '{'")?;
        let max = match self.peek() {
            Some('}') => {
                self.next();
                Some(min)
            }
            Some(',') => {
                self.next();
                let upper = if self.peek() == Some('}') { None } else { Some(self.parse_uint().ok_or("expected upper bound in '{...}'")?) };
                if self.next() != Some('}') {
                    return Err("unclosed '{' quantifier".into());
                }
                if let Some(hi) = upper {
                    if hi < min {
                        return Err("invalid '{min,max}' range".into());
                    }
                }
                upper
            }
            _ => return Err("malformed '{...}' quantifier".into()),
        };
        if min > 64 || max.is_some_and(|hi| hi > 64) {
            return Err("quantifier count too large".into());
        }
        Ok((min, max))
    }

    fn parse_uint(&mut self) -> Option<usize> {
        let start = self.pos;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.next();
        }
        (self.pos > start).then(|| self.chars[start..self.pos].iter().collect::<String>().parse().ok()).flatten()
    }

    fn parse_atom(&mut self) -> Result<Ast, String> {
        match self.next().ok_or("unexpected end of pattern")? {
            '.' => Ok(Ast::Atom(Matcher::Any)),
            '^' => Ok(Ast::AnchorStart),
            '$' => Ok(Ast::AnchorEnd),
            '(' => {
                if self.peek() == Some('?') {
                    self.next();
                    if self.next() != Some(':') {
                        return Err("unsupported group syntax '(?...)'".into());
                    }
                }
                let inner = self.parse_alt()?;
                if self.next() != Some(')') {
                    return Err("unclosed '('".into());
                }
                Ok(inner)
            }
            '[' => self.parse_class(),
            '\\' => self.parse_escape(),
            '*' | '+' | '?' | '{' | '}' => Err("dangling quantifier".into()),
            ch => Ok(Ast::Atom(Matcher::Literal(ch))),
        }
    }

    fn parse_escape(&mut self) -> Result<Ast, String> {
        match self.next().ok_or("trailing backslash")? {
            'd' => Ok(Ast::Atom(Matcher::Digit(false))),
            'D' => Ok(Ast::Atom(Matcher::Digit(true))),
            'w' => Ok(Ast::Atom(Matcher::Word(false))),
            'W' => Ok(Ast::Atom(Matcher::Word(true))),
            's' => Ok(Ast::Atom(Matcher::Space(false))),
            'S' => Ok(Ast::Atom(Matcher::Space(true))),
            c if c.is_ascii_digit() => Err("backreferences are not supported".into()),
            c => Ok(Ast::Atom(Matcher::Literal(c))),
        }
    }

    fn parse_class(&mut self) -> Result<Ast, String> {
        let negated = self.peek() == Some('^');
        if negated {
            self.next();
        }
        let mut ranges = Vec::new();
        while let Some(ch) = self.peek() {
            if ch == ']' && !ranges.is_empty() {
                self.next();
                return Ok(Ast::Atom(Matcher::Class { negated, ranges }));
            }
            let first = self.parse_class_char()?;
            if self.peek() == Some('-') && self.chars.get(self.pos + 1).is_some_and(|&c| c != ']') {
                self.next();
                let last = self.parse_class_char()?;
                if last < first {
                    return Err("invalid character class range".into());
                }
                ranges.push((first, last));
            } else {
                ranges.push((first, first));
            }
        }
        Err("unclosed '['".into())
    }

    fn parse_class_char(&mut self) -> Result<char, String> {
        match self.next().ok_or("unclosed '['")? {
            '\\' => self.next().ok_or_else(|| "trailing backslash in '['".into()),
            ch => Ok(ch),
        }
    }
}

const UNPATCHED: usize = usize::MAX;

fn patch(states: &mut [NfaState], outs: Vec<usize>, target: usize) {
    for id in outs {
        match &mut states[id] {
            NfaState::Match(_, out) | NfaState::AnchorStart(out) | NfaState::AnchorEnd(out) => {
                if *out == UNPATCHED {
                    *out = target;
                }
            }
            NfaState::Split(a, b) => {
                if *a == UNPATCHED {
                    *a = target;
                }
                if *b == UNPATCHED {
                    *b = target;
                }
            }
            NfaState::Accept => {}
        }
    }
}

fn emit_ast(ast: &Ast, states: &mut Vec<NfaState>) -> (usize, Vec<usize>) {
    match ast {
        Ast::Empty => {
            let id = states.len();
            states.push(NfaState::Split(UNPATCHED, UNPATCHED));
            (id, vec![id])
        }
        Ast::Atom(matcher) => {
            let id = states.len();
            states.push(NfaState::Match(matcher.clone(), UNPATCHED));
            (id, vec![id])
        }
        Ast::AnchorStart => {
            let id = states.len();
            states.push(NfaState::AnchorStart(UNPATCHED));
            (id, vec![id])
        }
        Ast::AnchorEnd => {
            let id = states.len();
            states.push(NfaState::AnchorEnd(UNPATCHED));
            (id, vec![id])
        }
        Ast::Seq(items) => {
            let mut iter = items.iter();
            let Some(first) = iter.next() else {
                return emit_ast(&Ast::Empty, states);
            };
            let (start, mut outs) = emit_ast(first, states);
            for item in iter {
                let (next_start, next_outs) = emit_ast(item, states);
                patch(states, outs, next_start);
                outs = next_outs;
            }
            (start, outs)
        }
        Ast::Alt(branches) => {
            let mut iter = branches.iter();
            let Some(first) = iter.next() else {
                return emit_ast(&Ast::Empty, states);
            };
            let (mut start, mut outs) = emit_ast(first, states);
            for branch in iter {
                let (b_start, b_outs) = emit_ast(branch, states);
                let split = states.len();
                states.push(NfaState::Split(start, b_start));
                start = split;
                outs.extend(b_outs);
            }
            (start, outs)
        }
        Ast::Repeat { inner, min, max } => {
            let mut seq = Vec::new();
            for _ in 0..*min {
                seq.push((**inner).clone());
            }
            match max {
                Some(hi) => {
                    for _ in *min..*hi {
                        seq.push(Ast::Alt(vec![(**inner).clone(), Ast::Empty]));
                    }
                    emit_ast(&Ast::Seq(seq), states)
                }
                None => {
                    let (loop_body_start, loop_body_outs) = emit_ast(inner, states);
                    let split = states.len();
                    states.push(NfaState::Split(loop_body_start, UNPATCHED));
                    patch(states, loop_body_outs, split);
                    if seq.is_empty() {
                        (split, vec![split])
                    } else {
                        let (req_start, req_outs) = emit_ast(&Ast::Seq(seq), states);
                        patch(states, req_outs, split);
                        (req_start, vec![split])
                    }
                }
            }
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use serde_json::json;

    /// Write a safetensors file with 32-bit numbers.
    pub fn save(path: &Path, tensors: &[(&str, &[usize], &[f32])]) {
        let mut list = serde_json::Map::new();
        list.insert("__metadata__".into(), json!({"format": "pt"}));
        let mut data = Vec::new();
        for (name, shape, numbers) in tensors {
            assert_eq!(shape.iter().product::<usize>(), numbers.len());
            let start = data.len();
            data.extend(numbers.iter().flat_map(|number| number.to_le_bytes()));
            let entry = json!({"dtype": "F32", "shape": shape, "data_offsets": [start, data.len()]});
            list.insert(name.to_string(), entry);
        }
        let list = serde_json::Value::Object(list).to_string();
        let mut file = (list.len() as u64).to_le_bytes().to_vec();
        file.extend(list.as_bytes());
        file.extend(data);
        fs::write(path, file).unwrap();
    }

    pub fn new_folder(name: &str) -> std::path::PathBuf {
        let folder = std::env::temp_dir().join(format!("echo_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(&folder).unwrap();
        folder
    }

    #[test]
    fn names_are_the_same_whoever_saved_the_model() {
        for name in [
            "thinker.model.layers.3.mlp.up_proj.weight",
            "model.layers.3.mlp.up_proj.weight",
            "base_model.model.model.layers.3.mlp.up_proj.weight",
        ] {
            assert_eq!(short_name(name), "layers.3.mlp.up_proj.weight");
        }
        assert_eq!(short_name("thinker.audio_tower.layers.0.fc1.bias"), "audio_tower.layers.0.fc1.bias");
        assert_eq!(short_name("thinker.model.norm.weight"), "norm.weight");
        assert_eq!(short_name("thinker.model.layers.1.self_attn.q_norm.weight"), "layers.1.self_attn.q_norm.weight");
        assert_eq!(short_name("thinker.lm_head.weight"), "lm_head.weight");
    }

    #[test]
    fn halves_are_read_exactly() {
        for (half, number) in [
            (0x0000, 0.0),
            (0x3C00, 1.0),
            (0xC000, -2.0),
            (0x3555, 0.333_251_95),
            (0x7BFF, 65_504.0),
            (0x0001, 5.960_464_5e-8),
            (0x03FF, 6.097_555e-5),
            (0x0400, 6.103_515_6e-5),
            (0x7C00, f32::INFINITY),
        ] {
            assert_eq!(from_half(half), number);
        }
        assert!(from_half(0x7E00).is_nan() && from_half(0x8000).is_sign_negative());
    }

    #[test]
    fn an_adapter_changes_exactly_the_layers_it_was_trained_on() {
        let folder = new_folder("adapter");
        let (base, adapter) = (folder.join("base"), folder.join("adapter"));
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(&adapter).unwrap();
        let layer: Vec<f32> = (0..6).map(|n| n as f32).collect();
        save(&base.join("model.safetensors"), &[("thinker.model.layers.0.mlp.up_proj.weight", &[2, 3], &layer)]);
        save(&adapter.join("adapter_model.safetensors"), &[
            ("base_model.model.model.layers.0.mlp.up_proj.lora_A.weight", &[1, 3], &[1.0, 0.0, -1.0]),
            ("base_model.model.model.layers.0.mlp.up_proj.lora_B.weight", &[2, 1], &[10.0, 100.0]),
        ]);
        let config = |more: &str| format!(r#"{{"peft_type":"LORA","lora_alpha":2,"base_model_name_or_path":""{more}}}"#);
        fs::write(adapter.join("adapter_config.json"), config("")).unwrap();

        let weights = Weights::open(&base).unwrap();
        let trained = Adapter::open(&adapter).unwrap();
        assert!(trained.len() == 1 && trained.base.is_none() && trained.fits(&weights));
        let name = "layers.0.mlp.up_proj.weight";
        let mut rows = weights.get(name).unwrap().read(0..6).unwrap();
        trained.apply(name, 0, &mut rows);
        assert_eq!(rows, [20.0, 1.0, -18.0, 203.0, 4.0, -195.0]);
        // It makes no difference if that is done one row at a time.
        let mut second = weights.get(name).unwrap().read(3..6).unwrap();
        trained.apply(name, 1, &mut second);
        assert_eq!(second, rows[3..]);
        let mut other = [1.0; 3];
        trained.apply("layers.1.mlp.up_proj.weight", 0, &mut other);
        assert_eq!(other, [1.0; 3]);

        fs::write(adapter.join("adapter_config.json"), config(r#","use_dora":true"#)).unwrap();
        assert!(Adapter::open(&adapter).unwrap_err().contains("merged"));
        // Trained on a model of another size.
        save(&base.join("model.safetensors"), &[("model.layers.0.mlp.up_proj.weight", &[3, 2], &layer)]);
        assert!(!trained.fits(&Weights::open(&base).unwrap()));
        fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn alpha_pattern_regex_matches_full_peft_module_names_like_v5() {
        let folder = new_folder("alpha_pattern_v5");
        let adapter = folder.join("adapter");
        fs::create_dir_all(&adapter).unwrap();
        // Mirrors Qwen3-ASR 1.7B v5: audio_tower r=16/alpha=32 (scale=2.0) and
        // model.layers[16..27] r=8/alpha=16 via regex alpha_pattern (scale=2.0, NOT 4.0).
        save(
            &adapter.join("adapter_model.safetensors"),
            &[
                ("base_model.model.audio_tower.layers.0.fc1.lora_A.weight", &[2, 2], &[1.0, 0.0, 0.0, 1.0]),
                ("base_model.model.audio_tower.layers.0.fc1.lora_B.weight", &[2, 2], &[1.0, 0.0, 0.0, 1.0]),
                ("base_model.model.model.layers.16.self_attn.q_proj.lora_A.weight", &[1, 2], &[1.0, 0.0]),
                ("base_model.model.model.layers.16.self_attn.q_proj.lora_B.weight", &[2, 1], &[1.0, 0.0]),
            ],
        );
        fs::write(
            adapter.join("adapter_config.json"),
            r#"{
                "peft_type": "LORA",
                "r": 2,
                "lora_alpha": 4,
                "rank_pattern": {".*model\\.layers\\..*": 1},
                "alpha_pattern": {".*model\\.layers\\..*": 2}
            }"#,
        )
        .unwrap();

        let trained = Adapter::open(&adapter).unwrap();
        assert_eq!(trained.len(), 2);

        let mut audio = [0.0f32; 4];
        trained.apply("audio_tower.layers.0.fc1.weight", 0, &mut audio);
        assert_eq!(audio, [2.0, 0.0, 0.0, 2.0], "audio_tower uses lora_alpha/r = 4/2 = 2.0");

        let mut llm = [0.0f32; 4];
        trained.apply("layers.16.self_attn.q_proj.weight", 0, &mut llm);
        assert_eq!(llm, [2.0, 0.0, 0.0, 0.0], "model.layers.* must match alpha_pattern => 2/1 = 2.0, not 4/1 = 4.0");

        // Unsupported lookaround syntax fails loudly instead of silently applying wrong scales.
        fs::write(
            adapter.join("adapter_config.json"),
            r#"{"peft_type":"LORA","lora_alpha":4,"alpha_pattern":{"(?=model).*":2}}"#,
        )
        .unwrap();
        assert!(Adapter::open(&adapter).unwrap_err().contains("alpha_pattern"));
        fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn half_a_download_is_noticed() {
        let folder = new_folder("cut_short");
        let path = folder.join("model.safetensors");
        save(&path, &[("lm_head.weight", &[4], &[1.0; 4])]);
        let whole = fs::read(&path).unwrap();
        fs::write(&path, &whole[..whole.len() - 1]).unwrap();
        assert!(Weights::open(&folder).unwrap_err().contains("cut short"));
        fs::write(&path, [0xFF; 20]).unwrap();
        assert!(Weights::open(&folder).unwrap_err().contains("damaged"));
        fs::remove_file(&path).unwrap();
        assert!(Weights::open(&folder).unwrap_err().contains("no model"));
        fs::remove_dir_all(&folder).unwrap();
    }
}
