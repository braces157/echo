//! Turns a trained Qwen3-ASR model into the two files the engine runs: the half that listens and
//! the half that writes.

use crate::add_model::gguf::{Model, Source, Stored, Table, Value};
use crate::add_model::weights::Weights;
use serde::Deserialize;
use serde_json::Value as Json;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

/// How a conversation is put to the model.
const CHAT: &str = "{%- for message in messages -%}
{{- '<|im_start|>' + message.role + '\\n' -}}
{%- if message.role == 'assistant' and message.reasoning_content is defined and message.reasoning_content -%}
{{- message.reasoning_content + '<asr_text>' -}}
{%- endif -%}
{{- message.content + '<|im_end|>\\n' -}}
{%- endfor -%}
{%- if add_generation_prompt -%}{{- '<|im_start|>assistant\\n' -}}{%- endif -%}
";

/// The settings a model comes with.
pub struct Config {
    text: Json,
    audio: Json,
}

impl Config {
    pub fn open(folder: &Path) -> Result<Self, String> {
        let config = read_json(&folder.join("config.json"))?;
        let parts = config.get("thinker_config").unwrap_or(&config);
        let part = |name: &str| parts.get(name).filter(|part| part.is_object()).cloned();
        match (part("text_config"), part("audio_config")) {
            (Some(text), Some(audio)) => Ok(Self { text, audio }),
            _ => {
                let kind = config.get("model_type").and_then(Json::as_str).unwrap_or("something else");
                Err(format!("This is not a Qwen3-ASR model but {kind}: {}", folder.display()))
            }
        }
    }

    /// How many numbers stand for a word. This tells the sizes of the model apart.
    pub fn width(&self) -> Result<usize, String> {
        number(&self.text, "hidden_size").map(|width| width as usize)
    }
}

fn read_json(path: &Path) -> Result<Json, String> {
    let text = fs::read(path).map_err(|e| format!("Can't read {}: {e}", path.display()))?;
    serde_json::from_slice(&text).map_err(|e| format!("{} is damaged: {e}", path.display()))
}

/// A setting, which may be tucked away with those about word positions.
fn setting<'a>(config: &'a Json, name: &str) -> Result<&'a Json, String> {
    let places = [Some(config), config.get("rope_scaling"), config.get("rope_parameters")];
    let found = places.into_iter().flatten().find_map(|place| place.get(name)).filter(|value| !value.is_null());
    found.ok_or_else(|| format!("config.json doesn't say what {name} is"))
}

fn number(config: &Json, name: &str) -> Result<f64, String> {
    setting(config, name)?.as_f64().ok_or_else(|| format!("{name} in config.json is not a number"))
}

fn count(config: &Json, name: &str) -> Result<Value, String> {
    number(config, name).map(|number| Value::Count(number as u32))
}

fn real(config: &Json, name: &str) -> Result<Value, String> {
    number(config, name).map(|number| Value::Real(number as f32))
}

fn table(weights: &Weights, from: &str, to: &str, stored: Stored) -> Result<Table, String> {
    let tensor = weights.get(from)?;
    Ok(Table {
        name: to.to_string(),
        shape: tensor.shape.clone(),
        // A list is small, and all that is added up later depends on it.
        stored: if tensor.shape.len() < 2 { Stored::Whole } else { stored },
        source: Source::Trained(from.to_string(), tensor.clone()),
    })
}

/// The half that turns what was heard into words. It is large, so the engine's own tool makes it
/// smaller afterwards, and until then it keeps all of its digits.
pub fn writer(name: &str, folder: &Path, config: &Config, weights: &Weights) -> Result<Model, String> {
    const LAYER: [(&str, &str); 11] = [
        ("input_layernorm", "attn_norm"),
        ("mlp.down_proj", "ffn_down"),
        ("mlp.gate_proj", "ffn_gate"),
        ("mlp.up_proj", "ffn_up"),
        ("post_attention_layernorm", "ffn_norm"),
        ("self_attn.k_norm", "attn_k_norm"),
        ("self_attn.k_proj", "attn_k"),
        ("self_attn.o_proj", "attn_output"),
        ("self_attn.q_norm", "attn_q_norm"),
        ("self_attn.q_proj", "attn_q"),
        ("self_attn.v_proj", "attn_v"),
    ];

    let text = &config.text;
    let layers = number(text, "num_hidden_layers")? as usize;
    let mut sections: Vec<i32> = setting(text, "mrope_section")?
        .as_array()
        .map(|sections| sections.iter().filter_map(Json::as_i64).map(|size| size as i32).collect())
        .unwrap_or_default();
    sections.resize(4, 0);

    let mut model = Model::default();
    model.set("general.architecture", Value::Text("qwen3vl".into()));
    model.set("general.type", Value::Text("model".into()));
    model.set("general.name", Value::Text(name.into()));
    model.set("general.file_type", Value::Count(1));
    model.set("general.quantization_version", Value::Count(2));
    model.set("qwen3vl.block_count", Value::Count(layers as u32));
    model.set("qwen3vl.context_length", count(text, "max_position_embeddings")?);
    model.set("qwen3vl.embedding_length", count(text, "hidden_size")?);
    model.set("qwen3vl.feed_forward_length", count(text, "intermediate_size")?);
    model.set("qwen3vl.attention.head_count", count(text, "num_attention_heads")?);
    model.set("qwen3vl.attention.head_count_kv", count(text, "num_key_value_heads")?);
    model.set("qwen3vl.attention.layer_norm_rms_epsilon", real(text, "rms_norm_eps")?);
    model.set("qwen3vl.attention.key_length", count(text, "head_dim")?);
    model.set("qwen3vl.attention.value_length", count(text, "head_dim")?);
    model.set("qwen3vl.rope.dimension_sections", Value::Numbers(sections));
    model.set("qwen3vl.rope.freq_base", real(text, "rope_theta")?);
    model.set("qwen3vl.n_deepstack_layers", Value::Count(0));
    let words = Words::open(folder, number(text, "vocab_size")? as usize)?;
    let end = words.texts.iter().position(|word| word == "<|im_end|>");
    let end = Value::Count(end.ok_or("The model's word list has no <|im_end|>")? as u32);
    model.set("tokenizer.ggml.model", Value::Text("gpt2".into()));
    model.set("tokenizer.ggml.pre", Value::Text("qwen2".into()));
    model.set("tokenizer.ggml.tokens", Value::Texts(words.texts));
    model.set("tokenizer.ggml.token_type", Value::Numbers(words.kinds));
    model.set("tokenizer.ggml.merges", Value::Texts(words.merges));
    model.set("tokenizer.ggml.add_bos_token", Value::Flag(false));
    model.set("tokenizer.ggml.clean_spaces", Value::Flag(false));
    model.set("tokenizer.ggml.bos_token_id", end.clone());
    model.set("tokenizer.ggml.eos_token_id", end);
    model.set("tokenizer.chat_template", Value::Text(CHAT.into()));

    // The same table is used to read words and to write them. Many models are saved with it in
    // there twice, and leaving one out saves the engine from loading it twice.
    model.tables.push(table(weights, "embed_tokens.weight", "token_embd.weight", Stored::Half)?);
    if !is_the_same(weights, "embed_tokens.weight", "lm_head.weight")? {
        model.tables.push(table(weights, "lm_head.weight", "output.weight", Stored::Half)?);
    }
    for layer in 0..layers {
        for (from, to) in LAYER {
            let (from, to) = (format!("layers.{layer}.{from}.weight"), format!("blk.{layer}.{to}.weight"));
            model.tables.push(table(weights, &from, &to, Stored::Half)?);
        }
    }
    model.tables.push(table(weights, "norm.weight", "output_norm.weight", Stored::Whole)?);
    Ok(model)
}

/// Whether two tables hold the same numbers, or there is only one of them.
fn is_the_same(weights: &Weights, name: &str, other: &str) -> Result<bool, String> {
    const PORTION: usize = 1 << 22;

    let (first, Some(second)) = (weights.get(name)?, weights.find(other)) else {
        return Ok(true);
    };
    if first.shape != second.shape {
        return Ok(false);
    }
    for start in (0..first.len()).step_by(PORTION) {
        let range = start..first.len().min(start + PORTION);
        let read = |tensor: &crate::add_model::weights::Tensor| tensor.read(range.clone());
        let (Ok(first), Ok(second)) = (read(first), read(second)) else {
            return Err("The model can't be read to its end".to_string());
        };
        if first != second {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The half that turns sound into something the other half understands.
pub fn listener(name: &str, config: &Config, weights: &Weights, audio_f16: bool) -> Result<Model, String> {
    const ENDS: [(&str, &str); 7] = [
        ("conv2d1", "a.conv2d.1"),
        ("conv2d2", "a.conv2d.2"),
        ("conv2d3", "a.conv2d.3"),
        ("conv_out", "a.conv_out"),
        ("ln_post", "a.post_ln"),
        ("proj1", "mm.a.mlp.1"),
        ("proj2", "mm.a.mlp.2"),
    ];
    const LAYER: [(&str, &str); 8] = [
        ("fc1", "ffn_up"),
        ("fc2", "ffn_down"),
        ("final_layer_norm", "ln2"),
        ("self_attn.k_proj", "attn_k"),
        ("self_attn.out_proj", "attn_out"),
        ("self_attn.q_proj", "attn_q"),
        ("self_attn.v_proj", "attn_v"),
        ("self_attn_layer_norm", "ln1"),
    ];

    let audio = &config.audio;
    let layers = number(audio, "encoder_layers")? as usize;
    let width = number(audio, "d_model")? as usize;

    let mut model = Model::default();
    model.set("general.architecture", Value::Text("clip".into()));
    model.set("general.type", Value::Text("mmproj".into()));
    model.set("general.name", Value::Text(name.into()));
    model.set("general.file_type", Value::Count(if audio_f16 { 1 } else { 7 }));
    model.set("general.quantization_version", Value::Count(2));
    model.set("clip.has_audio_encoder", Value::Flag(true));
    model.set("clip.audio.projector_type", Value::Text("qwen3a".into()));
    model.set("clip.audio.projection_dim", count(&config.text, "hidden_size")?);
    model.set("clip.audio.embedding_length", count(audio, "d_model")?);
    model.set("clip.audio.feed_forward_length", count(audio, "encoder_ffn_dim")?);
    model.set("clip.audio.block_count", Value::Count(layers as u32));
    model.set("clip.audio.attention.head_count", count(audio, "encoder_attention_heads")?);
    model.set("clip.audio.attention.layer_norm_epsilon", Value::Real(1e-5));
    model.set("clip.audio.num_mel_bins", count(audio, "num_mel_bins")?);

    model.tables.push(Table {
        name: "a.position_embd.weight".to_string(),
        shape: vec![POSITIONS, width],
        stored: Stored::Whole,
        source: Source::Made(positions(width)),
    });
    let names = ENDS.iter().map(|(from, to)| (from.to_string(), to.to_string())).chain((0..layers).flat_map(|layer| {
        LAYER.iter().map(move |(from, to)| (format!("layers.{layer}.{from}"), format!("a.blk.{layer}.{to}")))
    }));
    for (from, to) in names {
        for part in ["weight", "bias"] {
            let from = format!("audio_tower.{from}.{part}");
            if part == "bias" && weights.find(&from).is_none() {
                continue; // Not every layer has one.
            }
            let stored = if audio_f16 || from.contains(".conv") { Stored::Half } else { Stored::Bytes };
            let mut table = table(weights, &from, &format!("{to}.{part}"), stored)?;
            if from.contains(".conv2d") && part == "bias" {
                // One number for each picture, as wide and high as that is.
                table.shape.extend([1, 1]);
            }
            model.tables.push(table);
        }
    }
    Ok(model)
}

const POSITIONS: usize = 1_500;

/// Waves of different lengths, which tell the model when something was heard.
fn positions(width: usize) -> Vec<f32> {
    const LONGEST: f64 = 10_000.0;

    let half = width / 2;
    let step = (LONGEST.ln() / (half as f64 - 1.0)) as f32;
    let speeds: Vec<f32> = (0..half).map(|n| (-step * n as f32).exp()).collect();
    let waves = |at: usize, wave: fn(f32) -> f32| speeds.iter().map(move |speed| wave(at as f32 * speed));
    (0..POSITIONS).flat_map(|at| waves(at, f32::sin).chain(waves(at, f32::cos)).collect::<Vec<_>>()).collect()
}

/// All pieces of words the model knows, by number.
#[derive(Debug, Default, PartialEq)]
struct Words {
    texts: Vec<String>,
    kinds: Vec<i32>,
    /// Which pieces are put together to larger ones, the most important first.
    merges: Vec<String>,
}

impl Words {
    fn open(folder: &Path, size: usize) -> Result<Self, String> {
        const NORMAL: i32 = 1;
        const CONTROL: i32 = 3;
        const ADDED: i32 = 4;
        const UNUSED: i32 = 5;

        #[derive(Deserialize)]
        struct Added {
            content: String,
            #[serde(default)]
            special: bool,
        }
        type Vocabulary = BTreeMap<String, usize>;

        let parse = |json: &Json, what: &str| -> Result<Vocabulary, String> {
            Vocabulary::deserialize(json).map_err(|e| format!("The word list in {what} makes no sense: {e}"))
        };
        // Older models come with a file for each of these, newer ones with one for all of it.
        let (vocabulary, merges): (Vocabulary, Vec<String>) = if folder.join("vocab.json").exists() {
            let merges = folder.join("merges.txt");
            let merges = fs::read_to_string(&merges).map_err(|e| format!("Can't read {}: {e}", merges.display()))?;
            let merges = merges.lines().filter(|line| !line.is_empty() && !line.starts_with("#version"));
            (parse(&read_json(&folder.join("vocab.json"))?, "vocab.json")?, merges.map(str::to_string).collect())
        } else if folder.join("tokenizer.json").exists() {
            let all = read_json(&folder.join("tokenizer.json"))?;
            let merges = all["model"]["merges"].as_array().cloned().unwrap_or_default();
            let merges = merges.iter().filter_map(|merge| match merge {
                Json::Array(pair) => Some(format!("{} {}", pair.first()?.as_str()?, pair.get(1)?.as_str()?)),
                merge => merge.as_str().map(str::to_string),
            });
            (parse(&all["model"]["vocab"], "tokenizer.json")?, merges.collect())
        } else {
            return Err(format!("The word list (vocab.json) is missing in {}", folder.display()));
        };
        let added = read_json(&folder.join("tokenizer_config.json"))?;
        let added = BTreeMap::<String, Added>::deserialize(&added["added_tokens_decoder"])
            .map_err(|e| format!("tokenizer_config.json makes no sense: {e}"))?;

        let mut words = Self {
            texts: (0..size).map(|n| format!("[PAD{n}]")).collect(),
            kinds: vec![UNUSED; size],
            merges,
        };
        let known = vocabulary.into_iter().map(|(text, n)| (n, text, NORMAL));
        let added = added.into_iter().filter_map(|(n, word)| {
            let control = word.special || (word.content.starts_with("<|") && word.content.ends_with("|>"));
            Some((n.parse().ok()?, word.content, if control { CONTROL } else { ADDED }))
        });
        for (n, text, kind) in known.chain(added) {
            if n >= size {
                return Err(format!("The model's word list is longer than the {size} words it was made for"));
            }
            words.texts[n] = text;
            words.kinds[n] = kind;
        }
        Ok(words)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::add_model::weights::tests::{new_folder, save};

    #[test]
    fn the_word_list_is_read_from_old_and_new_models() {
        let folder = new_folder("words");
        let added = r#"{"added_tokens_decoder":{"3":{"content":"<|im_end|>","special":true},
            "4":{"content":"<asr_text>","special":false},"5":{"content":"<|file_sep|>","special":false}}}"#;
        fs::write(folder.join("tokenizer_config.json"), added).unwrap();
        assert!(Words::open(&folder, 7).unwrap_err().contains("missing"));

        fs::write(folder.join("tokenizer.json"), r#"{"model":{"vocab":{"a":0,"b":1,"ab":2},"merges":[["a","b"]]}}"#).unwrap();
        let new = Words::open(&folder, 7).unwrap();
        assert_eq!(new.texts, ["a", "b", "ab", "<|im_end|>", "<asr_text>", "<|file_sep|>", "[PAD6]"]);
        assert_eq!(new.kinds, [1, 1, 1, 3, 4, 3, 5]);
        assert_eq!(new.merges, ["a b"]);

        fs::write(folder.join("vocab.json"), r#"{"a":0,"b":1,"ab":2}"#).unwrap();
        fs::write(folder.join("merges.txt"), "#version: 0.2\na b\n").unwrap();
        assert_eq!(Words::open(&folder, 7).unwrap(), new);
        assert!(Words::open(&folder, 5).unwrap_err().contains("longer"));
        fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn other_models_are_turned_away_by_name() {
        let folder = new_folder("config");
        fs::write(folder.join("config.json"), r#"{"model_type":"whisper"}"#).unwrap();
        assert!(Config::open(&folder).err().unwrap().contains("whisper"));
        fs::write(folder.join("config.json"), r#"{"text_config":{"hidden_size":8},"audio_config":{}}"#).unwrap();
        let config = Config::open(&folder).unwrap();
        assert_eq!(config.width(), Ok(8));
        assert!(number(&config.text, "head_dim").unwrap_err().contains("head_dim"));
        fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn a_table_that_is_in_there_twice_is_left_out() {
        let folder = new_folder("tied");
        let path = folder.join("model.safetensors");
        let words = [1.0, 2.0, 3.0, 4.0];
        let same = |head: &[f32]| {
            save(&path, &[
                ("thinker.model.embed_tokens.weight", &[2, 2], &words),
                ("thinker.lm_head.weight", &[2, 2], head),
            ]);
            is_the_same(&Weights::open(&folder).unwrap(), "embed_tokens.weight", "lm_head.weight").unwrap()
        };
        assert!(same(&words));
        assert!(!same(&[1.0, 2.0, 3.0, 4.5]));
        save(&path, &[("model.embed_tokens.weight", &[2, 2], &words)]);
        assert!(is_the_same(&Weights::open(&folder).unwrap(), "embed_tokens.weight", "lm_head.weight").unwrap());
        fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn positions_are_waves() {
        let waves = positions(8);
        assert_eq!(waves.len(), POSITIONS * 8);
        assert_eq!(waves[..8], [0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 1.0]);
        assert!((waves[8] - 1f32.sin()).abs() < 1e-6 && (waves[8 + 3] - 1e-4f32.sin()).abs() < 1e-9);
    }
}
