//! Local Candle-based embedding runtime (`BertModel` and `qwen3::Model`) with lazy loading,
//! explicit unloading, length-sorted micro-batching, and token-aware text splitting.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

use candle_core::{DType, Device, IndexOp, Tensor};
use candle_nn::VarBuilder;
use candle_transformers::models::{bert, qwen3};
use siltbed_core::embedding::{EmbedKind, EmbedSpec, check_and_normalize};
use tokenizers::Tokenizer;

use crate::catalog::{BuiltinModel, ModelArchitecture, ModelDType, ModelFile};
use crate::files::open_regular_read;
use crate::{EmbedError, Embedder};

const BATCH_TOKEN_BUDGET: usize = 1000;
const INITIAL_WINDOW_BYTES_PER_TOKEN: usize = 16;
const MIN_WINDOW_BYTES: usize = 256;

#[derive(Debug, Clone)]
struct ModelProfile {
    models_dir: Option<PathBuf>,
    model_dir: PathBuf,
    architecture: ModelArchitecture,
    dtype: ModelDType,
    spec: EmbedSpec,
    expected_files: Option<&'static [ModelFile]>,
    #[cfg(test)]
    force_cpu: bool,
}

enum LoadedBackend {
    Bert(bert::BertModel),
    Qwen3(qwen3::Model),
}

struct LoadedModel {
    backend: LoadedBackend,
    device: Device,
    pad_token_id: u32,
    dtype: DType,
}

#[derive(Default)]
struct LoadedState {
    tokenizer: Option<Tokenizer>,
    model: Option<LoadedModel>,
}

/// Local Candle-based embedder for a [`BuiltinModel`].
///
/// Construction does not touch the filesystem or allocate GPU/CPU model weights; resources are
/// loaded lazily on first use and released completely by [`Embedder::unload`].
pub struct LocalEmbedder {
    profile: ModelProfile,
    state: Mutex<LoadedState>,
}

impl std::fmt::Debug for LocalEmbedder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalEmbedder")
            .field("model", &self.profile.spec.model)
            .field("architecture", &self.profile.architecture)
            .field("dimensions", &self.profile.spec.dimensions)
            .finish_non_exhaustive()
    }
}

impl LocalEmbedder {
    /// Construct a lazy local embedder rooted at `<models_dir>/<model.name>/`.
    pub fn new(models_dir: &Path, model: &'static BuiltinModel) -> Self {
        Self {
            profile: ModelProfile {
                models_dir: Some(models_dir.to_path_buf()),
                model_dir: models_dir.join(model.name),
                architecture: model.architecture,
                dtype: model.dtype,
                spec: model.spec(),
                expected_files: Some(model.files),
                #[cfg(test)]
                force_cpu: false,
            },
            state: Mutex::new(LoadedState::default()),
        }
    }

    #[cfg(test)]
    pub(crate) fn from_test_dir(
        model_dir: PathBuf,
        architecture: ModelArchitecture,
        dtype: ModelDType,
        spec: EmbedSpec,
        force_cpu: bool,
    ) -> Self {
        Self {
            profile: ModelProfile {
                models_dir: None,
                model_dir,
                architecture,
                dtype,
                spec,
                expected_files: None,
                force_cpu,
            },
            state: Mutex::new(LoadedState::default()),
        }
    }

    fn verify_files_present(&self) -> Result<(), EmbedError> {
        if let Some(models_dir) = &self.profile.models_dir {
            let root_meta = fs::symlink_metadata(models_dir).map_err(|err| {
                if err.kind() == std::io::ErrorKind::NotFound {
                    EmbedError::ModelMissing
                } else {
                    EmbedError::ModelInvalid {
                        reason: "models_dir_unreadable",
                    }
                }
            })?;
            if root_meta.file_type().is_symlink() || !root_meta.file_type().is_dir() {
                return Err(EmbedError::ModelInvalid {
                    reason: "models_dir_unsafe",
                });
            }
        }

        let dir_meta = fs::symlink_metadata(&self.profile.model_dir).map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                EmbedError::ModelMissing
            } else {
                EmbedError::ModelInvalid {
                    reason: "model_dir_unreadable",
                }
            }
        })?;
        if dir_meta.file_type().is_symlink() || !dir_meta.file_type().is_dir() {
            return Err(EmbedError::ModelInvalid {
                reason: "model_dir_unsafe",
            });
        }

        if let Some(files) = self.profile.expected_files {
            for file in files {
                let path = self.profile.model_dir.join(file.name);
                let meta = fs::symlink_metadata(&path).map_err(|err| {
                    if err.kind() == std::io::ErrorKind::NotFound {
                        EmbedError::ModelMissing
                    } else {
                        EmbedError::ModelInvalid {
                            reason: "model_file_unreadable",
                        }
                    }
                })?;
                if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                    return Err(EmbedError::ModelInvalid {
                        reason: "model_file_unsafe",
                    });
                }
                if meta.len() != file.size {
                    return Err(EmbedError::ModelInvalid {
                        reason: "file_size_mismatch",
                    });
                }
            }
        } else {
            for name in ["config.json", "tokenizer.json", "model.safetensors"] {
                let path = self.profile.model_dir.join(name);
                let meta = fs::symlink_metadata(&path).map_err(|err| {
                    if err.kind() == std::io::ErrorKind::NotFound {
                        EmbedError::ModelMissing
                    } else {
                        EmbedError::ModelInvalid {
                            reason: "model_file_unreadable",
                        }
                    }
                })?;
                if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                    return Err(EmbedError::ModelInvalid {
                        reason: "model_file_unsafe",
                    });
                }
            }
        }
        Ok(())
    }

    fn ensure_tokenizer<'a>(
        &self,
        state: &'a mut LoadedState,
    ) -> Result<&'a Tokenizer, EmbedError> {
        if state.tokenizer.is_none() {
            self.verify_files_present()?;
            let tokenizer = load_tokenizer(&self.profile.model_dir)?;
            state.tokenizer = Some(tokenizer);
        }
        state.tokenizer.as_ref().ok_or(EmbedError::Runtime {
            reason: "tokenizer_not_loaded",
        })
    }

    fn ensure_loaded<'a>(
        &self,
        state: &'a mut LoadedState,
    ) -> Result<(&'a Tokenizer, &'a LoadedModel), EmbedError> {
        if state.tokenizer.is_none() || state.model.is_none() {
            self.verify_files_present()?;
        }
        if state.tokenizer.is_none() {
            state.tokenizer = Some(load_tokenizer(&self.profile.model_dir)?);
        }
        if state.model.is_none() {
            let tokenizer = state.tokenizer.as_ref().ok_or(EmbedError::Runtime {
                reason: "tokenizer_not_loaded",
            })?;
            let loaded = load_model(&self.profile, tokenizer)?;
            state.model = Some(loaded);
        }
        match (&state.tokenizer, &state.model) {
            (Some(tokenizer), Some(model)) => Ok((tokenizer, model)),
            _ => Err(EmbedError::Runtime {
                reason: "model_not_loaded",
            }),
        }
    }
}

impl Embedder for LocalEmbedder {
    fn spec(&self) -> &EmbedSpec {
        &self.profile.spec
    }

    fn split<'a>(&self, text: &'a str) -> Result<Vec<&'a str>, EmbedError> {
        if text.trim().is_empty() {
            return Ok(Vec::new());
        }
        let mut guard = self.state.lock().map_err(|_| EmbedError::Runtime {
            reason: "state_lock_poisoned",
        })?;
        let tokenizer = self.ensure_tokenizer(&mut guard)?;
        split_text(
            tokenizer,
            &self.profile.spec.document_prefix,
            self.profile.spec.max_tokens,
            text,
        )
    }

    fn embed(
        &self,
        kind: EmbedKind,
        texts: &[&str],
        deadline: Instant,
    ) -> Result<Vec<Vec<f32>>, EmbedError> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        if Instant::now() >= deadline {
            return Err(EmbedError::DeadlineExceeded);
        }

        let mut guard = self.state.lock().map_err(|_| EmbedError::Runtime {
            reason: "state_lock_poisoned",
        })?;
        let (tokenizer, model) = self.ensure_loaded(&mut guard)?;

        if Instant::now() >= deadline {
            return Err(EmbedError::DeadlineExceeded);
        }

        let prefix = self.profile.spec.prefix(kind);
        let max_tokens = self.profile.spec.max_tokens;
        let mut encoded_rows = Vec::with_capacity(texts.len());
        for text in texts {
            let ids = encode_for_embed(tokenizer, prefix, text, kind, max_tokens)?;
            encoded_rows.push(ids);
        }

        let mut order: Vec<usize> = (0..encoded_rows.len()).collect();
        order.sort_by_key(|&idx| encoded_rows.get(idx).map_or(0, Vec::len));

        let mut outputs: Vec<Option<Vec<f32>>> = vec![None; texts.len()];
        let mut start = 0usize;
        while start < order.len() {
            if Instant::now() >= deadline {
                return Err(EmbedError::DeadlineExceeded);
            }
            let mut end = start + 1;
            while end < order.len() {
                let Some(&next_idx) = order.get(end) else {
                    break;
                };
                let next_len = encoded_rows.get(next_idx).map_or(0, Vec::len);
                let batch_count = end + 1 - start;
                if batch_count.saturating_mul(next_len) > BATCH_TOKEN_BUDGET {
                    break;
                }
                end += 1;
            }

            let Some(batch_indices) = order.get(start..end) else {
                return Err(EmbedError::Runtime {
                    reason: "batch_slice_oob",
                });
            };
            let mut batch_ids = Vec::with_capacity(batch_indices.len());
            for &idx in batch_indices {
                let ids = encoded_rows.get(idx).ok_or(EmbedError::Runtime {
                    reason: "token_index_oob",
                })?;
                batch_ids.push(ids.as_slice());
            }

            let batch_vectors = forward_batch(model, &batch_ids)?;
            if batch_vectors.len() != batch_indices.len() {
                return Err(EmbedError::Runtime {
                    reason: "batch_output_count_mismatch",
                });
            }
            for (&orig_idx, vec) in batch_indices.iter().zip(batch_vectors) {
                let slot = outputs.get_mut(orig_idx).ok_or(EmbedError::Runtime {
                    reason: "output_index_oob",
                })?;
                *slot = Some(vec);
            }
            start = end;
        }

        let mut ordered = Vec::with_capacity(texts.len());
        for slot in outputs {
            ordered.push(slot.ok_or(EmbedError::Runtime {
                reason: "missing_batch_output",
            })?);
        }

        check_and_normalize(ordered, texts.len(), self.profile.spec.dimensions).map_err(|_| {
            EmbedError::Runtime {
                reason: "invalid_model_output",
            }
        })
    }

    fn unload(&self) {
        if let Ok(mut guard) = self.state.lock() {
            // Wait for any in-flight GPU work before dropping weights and the Metal device so
            // buffer pools can be reclaimed promptly.
            if let Some(model) = guard.model.take() {
                let device = model.device;
                drop(model.backend);
                let _ = device.synchronize();
                drop(device);
            }
            guard.tokenizer = None;
        }
    }
}

fn read_model_bytes(path: &Path, name: &'static str) -> Result<Vec<u8>, EmbedError> {
    let mut handle = open_regular_read(path, name).map_err(|err| match err {
        crate::files::FilesError::Missing { .. } => EmbedError::ModelMissing,
        _ => EmbedError::ModelInvalid {
            reason: "model_file_unreadable",
        },
    })?;
    let mut bytes = Vec::new();
    handle
        .read_to_end(&mut bytes)
        .map_err(|_| EmbedError::ModelInvalid {
            reason: "model_file_read_failed",
        })?;
    Ok(bytes)
}

fn load_tokenizer(model_dir: &Path) -> Result<Tokenizer, EmbedError> {
    let bytes = read_model_bytes(&model_dir.join("tokenizer.json"), "tokenizer.json")?;
    let mut tokenizer = Tokenizer::from_bytes(&bytes).map_err(|_| EmbedError::ModelInvalid {
        reason: "tokenizer_parse_failed",
    })?;
    // Disable any baked-in truncation/padding so our explicit limits and padding apply uniformly.
    let _ = tokenizer.with_truncation(None);
    tokenizer.with_padding(None);
    // Treat special-token literals inside user text (e.g. `<|endoftext|>`) as ordinary text.
    tokenizer.set_encode_special_tokens(true);
    Ok(tokenizer)
}

fn select_device(profile: &ModelProfile) -> Device {
    #[cfg(test)]
    if profile.force_cpu {
        return Device::Cpu;
    }
    #[cfg(not(test))]
    let _ = profile;

    #[cfg(target_os = "macos")]
    {
        if let Ok(dev) = Device::new_metal(0) {
            dev
        } else {
            tracing::warn!(
                reason = "metal_unavailable",
                "falling back to CPU for embeddings"
            );
            Device::Cpu
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        Device::Cpu
    }
}

const fn candle_dtype(dtype: ModelDType) -> DType {
    match dtype {
        ModelDType::F32 => DType::F32,
        ModelDType::Bf16 => DType::BF16,
    }
}

fn load_model(profile: &ModelProfile, tokenizer: &Tokenizer) -> Result<LoadedModel, EmbedError> {
    let config_bytes = read_model_bytes(&profile.model_dir.join("config.json"), "config.json")?;
    let config_json: serde_json::Value =
        serde_json::from_slice(&config_bytes).map_err(|_| EmbedError::ModelInvalid {
            reason: "config_parse_failed",
        })?;

    let device = select_device(profile);
    let dtype = candle_dtype(profile.dtype);
    let weights_path = profile.model_dir.join("model.safetensors");

    // SAFETY: `model.safetensors` was verified to be an existing regular non-symlink file, and
    // `vb` (which owns the memory map) is dropped before this function returns after all tensors
    // are copied to `device`.
    #[allow(unsafe_code)]
    let vb = unsafe {
        VarBuilder::from_mmaped_safetensors(&[&weights_path], dtype, &device).map_err(|_| {
            EmbedError::ModelInvalid {
                reason: "weights_load_failed",
            }
        })?
    };

    let (backend, vocab_size) = match profile.architecture {
        ModelArchitecture::Bert => {
            let cfg: bert::Config =
                serde_json::from_slice(&config_bytes).map_err(|_| EmbedError::ModelInvalid {
                    reason: "bert_config_parse_failed",
                })?;
            if cfg.hidden_size != profile.spec.dimensions {
                return Err(EmbedError::ModelInvalid {
                    reason: "dimension_mismatch",
                });
            }
            let vocab_size = cfg.vocab_size;
            let model = bert::BertModel::load(vb, &cfg).map_err(|_| EmbedError::ModelInvalid {
                reason: "bert_weights_load_failed",
            })?;
            (LoadedBackend::Bert(model), vocab_size)
        }
        ModelArchitecture::Qwen3 => {
            let mut cfg: qwen3::Config =
                serde_json::from_slice(&config_bytes).map_err(|_| EmbedError::ModelInvalid {
                    reason: "qwen3_config_parse_failed",
                })?;
            if cfg.hidden_size != profile.spec.dimensions {
                return Err(EmbedError::ModelInvalid {
                    reason: "dimension_mismatch",
                });
            }
            // Cap rotary tables to the embedding spec limit instead of allocating 32k positions.
            cfg.max_position_embeddings = cfg.max_position_embeddings.min(profile.spec.max_tokens);
            let vocab_size = cfg.vocab_size;
            // Qwen3 embedding checkpoints omit the `model.` prefix expected by `qwen3::Model`.
            let renamed =
                vb.rename_f(|name| name.strip_prefix("model.").unwrap_or(name).to_owned());
            let model = qwen3::Model::new(&cfg, renamed).map_err(|_| EmbedError::ModelInvalid {
                reason: "qwen3_weights_load_failed",
            })?;
            (LoadedBackend::Qwen3(model), vocab_size)
        }
    };

    let pad_token_id =
        resolve_pad_token_id(profile.architecture, tokenizer, &config_json, vocab_size);

    Ok(LoadedModel {
        backend,
        device,
        pad_token_id,
        dtype,
    })
}

fn resolve_pad_token_id(
    arch: ModelArchitecture,
    tokenizer: &Tokenizer,
    config_json: &serde_json::Value,
    vocab_size: usize,
) -> u32 {
    let within_vocab = |id: u32| (id as usize) < vocab_size;
    let config_u32 = |key: &str| {
        config_json
            .get(key)
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .filter(|&id| within_vocab(id))
    };

    match arch {
        ModelArchitecture::Bert => {
            // Prefer the tokenizer's explicit `<pad>`/`[PAD]` over `config.json` because XLM-R
            // based e5 checkpoints declare `pad_token_id = 0` (`<s>`) while `<pad>` is id 1.
            tokenizer
                .token_to_id("<pad>")
                .filter(|&id| within_vocab(id))
                .or_else(|| {
                    tokenizer
                        .token_to_id("[PAD]")
                        .filter(|&id| within_vocab(id))
                })
                .or_else(|| config_u32("pad_token_id"))
                .unwrap_or(0)
        }
        ModelArchitecture::Qwen3 => tokenizer
            .token_to_id("<|endoftext|>")
            .filter(|&id| within_vocab(id))
            .or_else(|| {
                tokenizer
                    .token_to_id("<pad>")
                    .filter(|&id| within_vocab(id))
            })
            .or_else(|| config_u32("pad_token_id"))
            .or_else(|| config_u32("eos_token_id"))
            .unwrap_or(0),
    }
}

fn encode_for_embed(
    tokenizer: &Tokenizer,
    prefix: &str,
    text: &str,
    kind: EmbedKind,
    max_tokens: usize,
) -> Result<Vec<u32>, EmbedError> {
    if max_tokens == 0 {
        return Err(EmbedError::ModelInvalid {
            reason: "zero_max_tokens",
        });
    }
    let trimmed = text.trim();
    let mut input = String::with_capacity(prefix.len() + trimmed.len());
    input.push_str(prefix);
    input.push_str(trimmed);

    let encoding = tokenizer
        .encode(input, true)
        .map_err(|_| EmbedError::Runtime {
            reason: "tokenize_failed",
        })?;
    let mut ids = encoding.get_ids().to_vec();
    if ids.is_empty() {
        return Err(EmbedError::Runtime {
            reason: "empty_tokens",
        });
    }
    if ids.len() > max_tokens {
        match kind {
            EmbedKind::Document => return Err(EmbedError::InputTooLong),
            EmbedKind::Query => {
                // Keep a trailing special EOS token (e.g. `</s>` or `<|endoftext|>`) when present.
                let last_is_special = encoding
                    .get_special_tokens_mask()
                    .last()
                    .is_some_and(|&m| m != 0);
                if last_is_special && max_tokens >= 2 {
                    if let Some(&last_id) = ids.last() {
                        ids.truncate(max_tokens - 1);
                        ids.push(last_id);
                    }
                } else {
                    ids.truncate(max_tokens);
                }
            }
        }
    }
    Ok(ids)
}

fn forward_batch(model: &LoadedModel, batch: &[&[u32]]) -> Result<Vec<Vec<f32>>, EmbedError> {
    let batch_size = batch.len();
    let max_len = batch
        .iter()
        .map(|ids| ids.len())
        .max()
        .ok_or(EmbedError::Runtime {
            reason: "empty_batch",
        })?;
    if max_len == 0 {
        return Err(EmbedError::Runtime {
            reason: "empty_tokens",
        });
    }

    let total_elems = batch_size.checked_mul(max_len).ok_or(EmbedError::Runtime {
        reason: "batch_size_overflow",
    })?;
    let mut flat = vec![model.pad_token_id; total_elems];
    let mut mask = vec![0.0_f32; total_elems];

    for (row_idx, ids) in batch.iter().enumerate() {
        let row_start = row_idx * max_len;
        let row_end = row_start + ids.len();
        let flat_slice = flat
            .get_mut(row_start..row_end)
            .ok_or(EmbedError::Runtime {
                reason: "flat_slice_oob",
            })?;
        flat_slice.copy_from_slice(ids);
        let mask_slice = mask
            .get_mut(row_start..row_end)
            .ok_or(EmbedError::Runtime {
                reason: "mask_slice_oob",
            })?;
        mask_slice.fill(1.0);
    }

    let input_ids = Tensor::from_vec(flat, (batch_size, max_len), &model.device).map_err(|_| {
        EmbedError::Runtime {
            reason: "tensor_input_failed",
        }
    })?;

    let pooled = match &model.backend {
        LoadedBackend::Bert(bert_model) => {
            forward_bert(bert_model, &input_ids, mask, batch_size, max_len, model)?
        }
        LoadedBackend::Qwen3(qwen_model) => forward_qwen3(qwen_model, &input_ids, batch)?,
    };

    pooled.to_vec2::<f32>().map_err(|_| EmbedError::Runtime {
        reason: "tensor_to_vec_failed",
    })
}

fn forward_bert(
    bert_model: &bert::BertModel,
    input_ids: &Tensor,
    mask: Vec<f32>,
    batch_size: usize,
    max_len: usize,
    model: &LoadedModel,
) -> Result<Tensor, EmbedError> {
    let token_type_ids = input_ids.zeros_like().map_err(|_| EmbedError::Runtime {
        reason: "tensor_zeros_failed",
    })?;
    let mask_f32 = Tensor::from_vec(mask, (batch_size, max_len), &model.device).map_err(|_| {
        EmbedError::Runtime {
            reason: "tensor_mask_failed",
        }
    })?;
    let mask_for_model = if model.dtype == DType::F32 {
        mask_f32.clone()
    } else {
        mask_f32
            .to_dtype(model.dtype)
            .map_err(|_| EmbedError::Runtime {
                reason: "tensor_mask_cast_failed",
            })?
    };
    let hidden = bert_model
        .forward(input_ids, &token_type_ids, Some(&mask_for_model))
        .map_err(|_| EmbedError::Runtime {
            reason: "bert_forward_failed",
        })?;
    let hidden_f32 = hidden
        .to_dtype(DType::F32)
        .map_err(|_| EmbedError::Runtime {
            reason: "tensor_cast_f32_failed",
        })?;
    let weights = mask_f32.unsqueeze(2).map_err(|_| EmbedError::Runtime {
        reason: "tensor_unsqueeze_failed",
    })?;
    let summed = hidden_f32
        .broadcast_mul(&weights)
        .and_then(|t| t.sum(1))
        .map_err(|_| EmbedError::Runtime {
            reason: "bert_pool_sum_failed",
        })?;
    let denom = weights.sum(1).map_err(|_| EmbedError::Runtime {
        reason: "bert_pool_denom_failed",
    })?;
    summed
        .broadcast_div(&denom)
        .map_err(|_| EmbedError::Runtime {
            reason: "bert_pool_div_failed",
        })
}

fn forward_qwen3(
    qwen_model: &qwen3::Model,
    input_ids: &Tensor,
    batch: &[&[u32]],
) -> Result<Tensor, EmbedError> {
    // `qwen3::Model::forward` appends to a private KV cache; cloning the fresh template only
    // clones Arc handles and gives each batch an empty cache.
    let hidden = qwen_model
        .clone()
        .forward(input_ids, 0)
        .map_err(|_| EmbedError::Runtime {
            reason: "qwen3_forward_failed",
        })?;
    let mut rows = Vec::with_capacity(batch.len());
    for (row_idx, ids) in batch.iter().enumerate() {
        let last_pos = ids.len().checked_sub(1).ok_or(EmbedError::Runtime {
            reason: "empty_tokens",
        })?;
        let row = hidden
            .i((row_idx, last_pos))
            .map_err(|_| EmbedError::Runtime {
                reason: "qwen3_pool_index_failed",
            })?;
        rows.push(row);
    }
    Tensor::stack(&rows, 0)
        .and_then(|t| t.to_dtype(DType::F32))
        .map_err(|_| EmbedError::Runtime {
            reason: "qwen3_pool_stack_failed",
        })
}

fn token_count(tokenizer: &Tokenizer, prefix: &str, piece: &str) -> Result<usize, EmbedError> {
    let mut input = String::with_capacity(prefix.len() + piece.len());
    input.push_str(prefix);
    input.push_str(piece);
    let encoding = tokenizer
        .encode(input, true)
        .map_err(|_| EmbedError::Runtime {
            reason: "tokenize_failed",
        })?;
    Ok(encoding.len())
}

fn fits_limit(
    tokenizer: &Tokenizer,
    doc_prefix: &str,
    max_tokens: usize,
    piece: &str,
) -> Result<bool, EmbedError> {
    if token_count(tokenizer, doc_prefix, piece)? > max_tokens {
        return Ok(false);
    }
    let trimmed = piece.trim();
    if trimmed.len() != piece.len() && token_count(tokenizer, doc_prefix, trimmed)? > max_tokens {
        return Ok(false);
    }
    Ok(true)
}

fn split_text<'a>(
    tokenizer: &Tokenizer,
    doc_prefix: &str,
    max_tokens: usize,
    text: &'a str,
) -> Result<Vec<&'a str>, EmbedError> {
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    if max_tokens == 0 {
        return Err(EmbedError::ModelInvalid {
            reason: "zero_max_tokens",
        });
    }

    let mut chunks = Vec::new();
    let mut pos = 0usize;
    let total_len = text.len();

    while pos < total_len {
        let rest = text.get(pos..).ok_or(EmbedError::Runtime {
            reason: "split_slice_oob",
        })?;

        // Grow a local lookahead window exponentially so total splitting stays near-linear in
        // `text.len()` instead of re-tokenizing the full remaining suffix on every chunk.
        let mut window_target = max_tokens
            .saturating_mul(INITIAL_WINDOW_BYTES_PER_TOKEN)
            .max(MIN_WINDOW_BYTES);
        let window_end = loop {
            let cand_end = ceil_char_boundary(rest, window_target.min(rest.len()));
            let cand_slice = rest.get(..cand_end).ok_or(EmbedError::Runtime {
                reason: "window_slice_oob",
            })?;
            if fits_limit(tokenizer, doc_prefix, max_tokens, cand_slice)? {
                if cand_end == rest.len() {
                    chunks.push(rest);
                    return Ok(chunks);
                }
                window_target = window_target.saturating_mul(2);
            } else {
                break cand_end;
            }
        };

        let window = rest.get(..window_end).ok_or(EmbedError::Runtime {
            reason: "window_slice_oob",
        })?;
        let chosen = choose_split_point(tokenizer, doc_prefix, max_tokens, window)?;
        if chosen == 0 || chosen > rest.len() || !rest.is_char_boundary(chosen) {
            return Err(EmbedError::InputTooLong);
        }
        let piece = rest.get(..chosen).ok_or(EmbedError::Runtime {
            reason: "chunk_slice_oob",
        })?;
        chunks.push(piece);
        pos += chosen;
    }

    Ok(chunks)
}

fn choose_split_point(
    tokenizer: &Tokenizer,
    doc_prefix: &str,
    max_tokens: usize,
    window: &str,
) -> Result<usize, EmbedError> {
    let mut prefixed = String::with_capacity(doc_prefix.len() + window.len());
    prefixed.push_str(doc_prefix);
    prefixed.push_str(window);
    let encoding = tokenizer
        .encode(prefixed, true)
        .map_err(|_| EmbedError::Runtime {
            reason: "tokenize_failed",
        })?;

    let prefix_bytes = doc_prefix.len();
    let offsets = encoding.get_offsets();
    let special_mask = encoding.get_special_tokens_mask();

    let mut token_ends = Vec::with_capacity(offsets.len());
    for (idx, &(start, end)) in offsets.iter().enumerate() {
        if special_mask.get(idx).copied().unwrap_or(0) != 0 {
            continue;
        }
        if end <= prefix_bytes || start >= end {
            continue;
        }
        let raw_end = end.saturating_sub(prefix_bytes).min(window.len());
        let aligned = floor_char_boundary(window, raw_end);
        if aligned > 0 && aligned < window.len() && token_ends.last().copied() != Some(aligned) {
            token_ends.push(aligned);
        }
    }
    token_ends.sort_unstable();
    token_ends.dedup();

    let max_fit_end = find_max_fit_end(tokenizer, doc_prefix, max_tokens, window, &token_ends)?;
    if max_fit_end == 0 {
        return Err(EmbedError::InputTooLong);
    }

    let min_preferred = max_fit_end / 2;
    let preferred_candidates =
        collect_preferred_boundaries(window, &token_ends, min_preferred, max_fit_end);
    for cand in preferred_candidates {
        if cand > 0
            && cand <= max_fit_end
            && window.is_char_boundary(cand)
            && let Some(slice) = window.get(..cand)
            && fits_limit(tokenizer, doc_prefix, max_tokens, slice)?
        {
            return Ok(cand);
        }
    }

    Ok(max_fit_end)
}

fn find_max_fit_end(
    tokenizer: &Tokenizer,
    doc_prefix: &str,
    max_tokens: usize,
    window: &str,
    token_ends: &[usize],
) -> Result<usize, EmbedError> {
    if !token_ends.is_empty() {
        let mut lo = 0usize;
        let mut hi = token_ends.len();
        let mut best = 0usize;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let Some(&offset) = token_ends.get(mid) else {
                break;
            };
            let Some(slice) = window.get(..offset) else {
                hi = mid;
                continue;
            };
            if fits_limit(tokenizer, doc_prefix, max_tokens, slice)? {
                best = offset;
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if best > 0 {
            return Ok(best);
        }
    }

    // Fallback when tokenizer offsets were imprecise or the first token alone exceeded `max_tokens`:
    // binary-search directly over UTF-8 character boundaries of `window`.
    let char_ends: Vec<usize> = window
        .char_indices()
        .map(|(idx, ch)| idx + ch.len_utf8())
        .filter(|&end| end < window.len())
        .collect();

    let mut lo = 0usize;
    let mut hi = char_ends.len();
    let mut best = 0usize;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let Some(&offset) = char_ends.get(mid) else {
            break;
        };
        let Some(slice) = window.get(..offset) else {
            hi = mid;
            continue;
        };
        if fits_limit(tokenizer, doc_prefix, max_tokens, slice)? {
            best = offset;
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    Ok(best)
}

fn collect_preferred_boundaries(
    window: &str,
    token_ends: &[usize],
    min_preferred: usize,
    max_fit_end: usize,
) -> Vec<usize> {
    let mut tok_newline = None;
    let mut tok_sentence = None;
    let mut tok_whitespace = None;

    for &end in token_ends.iter().rev() {
        if end > max_fit_end {
            continue;
        }
        if end < min_preferred {
            break;
        }
        let Some(prefix) = window.get(..end) else {
            continue;
        };
        if tok_newline.is_none() && prefix.ends_with('\n') {
            tok_newline = Some(end);
            break;
        }
        if tok_sentence.is_none() && ends_with_sentence_boundary(prefix) {
            tok_sentence = Some(end);
        }
        if tok_whitespace.is_none() && prefix.chars().next_back().is_some_and(char::is_whitespace) {
            tok_whitespace = Some(end);
        }
    }

    let mut candidates = Vec::with_capacity(6);
    if let Some(b) = tok_newline {
        candidates.push(b);
    }
    if let Some(b) = tok_sentence {
        push_unique(&mut candidates, b);
    }
    if let Some(b) = tok_whitespace {
        push_unique(&mut candidates, b);
    }

    // If multi-character tokens merged a natural separator (e.g. `"\n\n"` or `". "`), also try
    // character-level natural boundaries within the preferred range.
    if tok_newline.is_none()
        && let Some(slice) = window.get(..max_fit_end)
    {
        if let Some(idx) = slice.rfind('\n') {
            let end = idx + 1;
            if end >= min_preferred {
                push_unique(&mut candidates, end);
            }
        }
        if tok_sentence.is_none() {
            for (idx, ch) in slice.char_indices().rev() {
                let end = idx + ch.len_utf8();
                if end < min_preferred {
                    break;
                }
                if is_sentence_punct(ch) {
                    push_unique(&mut candidates, end);
                    break;
                }
            }
        }
        if tok_whitespace.is_none() {
            for (idx, ch) in slice.char_indices().rev() {
                let end = idx + ch.len_utf8();
                if end < min_preferred {
                    break;
                }
                if ch.is_whitespace() {
                    push_unique(&mut candidates, end);
                    break;
                }
            }
        }
    }

    candidates
}

fn push_unique(out: &mut Vec<usize>, value: usize) {
    if !out.contains(&value) {
        out.push(value);
    }
}

fn ends_with_sentence_boundary(s: &str) -> bool {
    let trimmed = s.trim_end_matches(|c: char| c.is_whitespace() && c != '\n');
    trimmed.chars().next_back().is_some_and(is_sentence_punct)
}

const fn is_sentence_punct(ch: char) -> bool {
    matches!(ch, '.' | '!' | '?' | ';' | '。' | '！' | '？' | '；')
}

fn floor_char_boundary(s: &str, idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    let mut pos = idx;
    while pos > 0 && !s.is_char_boundary(pos) {
        pos -= 1;
    }
    pos
}

fn ceil_char_boundary(s: &str, idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    let mut pos = idx;
    while pos < s.len() && !s.is_char_boundary(pos) {
        pos += 1;
    }
    pos
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use siltbed_core::embedding::Pooling;

    fn fixture_dir(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join(name)
    }

    fn json_f32_vec(val: &serde_json::Value) -> Vec<f32> {
        #[allow(clippy::cast_possible_truncation)]
        val.as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_f64().unwrap() as f32)
            .collect()
    }

    fn cosine(a: &[f32], b: &[f32]) -> f32 {
        a.iter().zip(b).map(|(x, y)| x * y).sum()
    }

    fn tiny_embedder(name: &str, force_cpu: bool) -> (LocalEmbedder, serde_json::Value) {
        let dir = fixture_dir(name);
        let reference: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.join("reference.json")).unwrap()).unwrap();
        let max_tokens = usize::try_from(reference["max_tokens"].as_u64().unwrap()).unwrap();
        let query_prefix = reference["prefixes"]["query"].as_str().unwrap().to_owned();
        let document_prefix = reference["prefixes"]["document"]
            .as_str()
            .unwrap()
            .to_owned();
        let (arch, pooling) = if name == "tiny-bert" {
            (ModelArchitecture::Bert, Pooling::Mean)
        } else {
            (ModelArchitecture::Qwen3, Pooling::LastToken)
        };
        let spec = EmbedSpec {
            provider: "builtin".to_owned(),
            model: name.to_owned(),
            revision: "fixture".to_owned(),
            dimensions: 32,
            max_tokens,
            query_prefix,
            document_prefix,
            pooling,
        };
        (
            LocalEmbedder::from_test_dir(dir, arch, ModelDType::F32, spec, force_cpu),
            reference,
        )
    }

    fn assert_tiny_model_matches_reference(name: &str) {
        let (embedder, reference) = tiny_embedder(name, false);
        let cases = reference["cases"].as_array().unwrap();
        let texts: Vec<&str> = cases.iter().map(|c| c["text"].as_str().unwrap()).collect();
        let deadline = Instant::now() + Duration::from_secs(30);

        // Verify token IDs and single-item vectors for both Query and Document.
        for (kind, key) in [
            (EmbedKind::Query, "query"),
            (EmbedKind::Document, "document"),
        ] {
            let mut single_vecs = Vec::with_capacity(cases.len());
            {
                let mut guard = embedder.state.lock().unwrap();
                let tok = embedder.ensure_tokenizer(&mut guard).unwrap();
                for case in cases {
                    let text = case["text"].as_str().unwrap();
                    let expected_ids: Vec<u32> = case[key]["ids"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|v| u32::try_from(v.as_u64().unwrap()).unwrap())
                        .collect();
                    let got_ids = encode_for_embed(
                        tok,
                        embedder.spec().prefix(kind),
                        text,
                        kind,
                        embedder.spec().max_tokens,
                    )
                    .unwrap();
                    assert_eq!(got_ids, expected_ids, "{name} {key} tokens for {text:?}");
                }
            }

            for case in cases {
                let text = case["text"].as_str().unwrap();
                let ref_vec = json_f32_vec(&case[key]["vector"]);
                let got = embedder.embed(kind, &[text], deadline).unwrap().remove(0);
                let sim = cosine(&got, &ref_vec);
                assert!(
                    sim >= 0.9999,
                    "{name} {key} single cosine {sim} < 0.9999 for {text:?}"
                );
                single_vecs.push(got);
            }

            // Batched output (with shuffled lengths) must match single outputs and preserve input order.
            let batch_vecs = embedder.embed(kind, &texts, deadline).unwrap();
            assert_eq!(batch_vecs.len(), single_vecs.len());
            for (idx, (b, s)) in batch_vecs.iter().zip(&single_vecs).enumerate() {
                let sim = cosine(b, s);
                assert!(
                    sim >= 0.9999,
                    "{name} {key} batch vs single[{idx}] cosine {sim} < 0.9999"
                );
            }
        }
    }

    #[test]
    fn tiny_bert_matches_reference_tokens_and_vectors_and_batch_matches_single() {
        assert_tiny_model_matches_reference("tiny-bert");
    }

    #[test]
    fn tiny_qwen3_matches_reference_tokens_and_vectors_and_batch_matches_single() {
        assert_tiny_model_matches_reference("tiny-qwen3");
    }

    #[test]
    fn special_tokens_in_text_are_encoded_as_literal_text() {
        let deadline = Instant::now() + Duration::from_secs(30);
        let tricky = "<s> </s> <|endoftext|> [CLS]";

        // Qwen3 BPE: `<|endoftext|>` is an added special token, not a BPE piece; with
        // `set_encode_special_tokens(true)` it must be tokenized as ordinary bytes rather than EOS.
        let (qwen, _) = tiny_embedder("tiny-qwen3", true);
        {
            let mut guard = qwen.state.lock().unwrap();
            let tok = qwen.ensure_tokenizer(&mut guard).unwrap();
            assert!(tok.get_encode_special_tokens());
            let eos = tok.token_to_id("<|endoftext|>").unwrap();
            let ids = encode_for_embed(
                tok,
                qwen.spec().document_prefix.as_str(),
                tricky,
                EmbedKind::Document,
                qwen.spec().max_tokens,
            )
            .unwrap();
            assert_eq!(*ids.last().unwrap(), eos);
            assert!(
                !ids[..ids.len() - 1].contains(&eos),
                "literal `<|endoftext|>` must not produce EOS inside text: {ids:?}"
            );
        }
        let qwen_out = qwen
            .embed(EmbedKind::Document, &[tricky], deadline)
            .unwrap();
        assert_eq!(qwen_out.len(), 1);
        assert!(qwen_out[0].iter().all(|v| v.is_finite()));

        // BERT Unigram: verify `encode_special_tokens` is enabled and special-marker input embeds
        // cleanly without crashing or returning non-finite values.
        let (bert, _) = tiny_embedder("tiny-bert", true);
        {
            let mut guard = bert.state.lock().unwrap();
            let tok = bert.ensure_tokenizer(&mut guard).unwrap();
            assert!(tok.get_encode_special_tokens());
        }
        let bert_out = bert
            .embed(EmbedKind::Document, &[tricky], deadline)
            .unwrap();
        assert_eq!(bert_out.len(), 1);
        assert!(bert_out[0].iter().all(|v| v.is_finite()));
    }

    #[test]
    fn document_over_limit_errors_and_query_over_limit_truncates() {
        let deadline = Instant::now() + Duration::from_secs(30);
        let long_text = "The daemon owns the only write connection to the database. ".repeat(20);

        for name in ["tiny-bert", "tiny-qwen3"] {
            let (embedder, _) = tiny_embedder(name, true);
            let doc_err = embedder
                .embed(EmbedKind::Document, &[&long_text], deadline)
                .unwrap_err();
            assert_eq!(doc_err, EmbedError::InputTooLong);
            assert_eq!(doc_err.code(), "input_too_long");

            let q_out = embedder
                .embed(EmbedKind::Query, &[&long_text], deadline)
                .unwrap();
            assert_eq!(q_out.len(), 1);
            assert_eq!(q_out[0].len(), 32);
        }
    }

    #[test]
    fn split_preserves_text_respects_limit_and_prefers_natural_boundaries() {
        let deadline = Instant::now() + Duration::from_secs(30);

        for name in ["tiny-bert", "tiny-qwen3"] {
            let (embedder, _) = tiny_embedder(name, true);
            assert_eq!(embedder.split("").unwrap(), Vec::<&str>::new());
            assert_eq!(embedder.split("   \n\t\r\n  ").unwrap(), Vec::<&str>::new());

            let short = "数据库迁移失败时先做一份备份。";
            assert_eq!(embedder.split(short).unwrap(), vec![short]);

            // Mix paragraphs, CJK, emoji, NFKC-expanding characters (`ﬁ`, `½`, `①`), and a run
            // with no whitespace so both natural-boundary and hard-boundary paths are exercised.
            let sample = format!(
                "{}\n{}\n{}",
                "数据库迁移失败时先做一份备份，再检查版本号。\n".repeat(14),
                "naïve café ✅ ﬁ ½ ① fn main() { println!(\"hello, 世界\"); } ".repeat(14),
                "x".repeat(400)
            );
            let chunks = embedder.split(&sample).unwrap();
            assert!(chunks.len() > 2);
            assert_eq!(chunks.concat(), sample);
            assert!(chunks.iter().all(|c| !c.is_empty()));

            // Verify every chunk fits under both `embed(Document)` and raw `prefix + chunk`.
            let vecs = embedder
                .embed(EmbedKind::Document, &chunks, deadline)
                .unwrap();
            assert_eq!(vecs.len(), chunks.len());
            {
                let mut guard = embedder.state.lock().unwrap();
                let tok = embedder.ensure_tokenizer(&mut guard).unwrap();
                for chunk in &chunks {
                    assert!(
                        token_count(tok, &embedder.spec().document_prefix, chunk).unwrap()
                            <= embedder.spec().max_tokens
                    );
                }
            }

            // First chunk in the newline-rich section should end at a newline.
            assert!(
                chunks[0].ends_with('\n'),
                "{name}: expected first chunk to break at newline, got {:?}",
                &chunks[0][chunks[0].len().saturating_sub(20)..]
            );
        }
    }

    #[test]
    fn split_scales_linearly_on_long_text() {
        let (embedder, _) = tiny_embedder("tiny-bert", true);
        let unit = "The daemon owns the only write connection to the database.\n";
        let small = unit.repeat(20);
        let large = unit.repeat(160);

        // Warm up tokenizer load before timing.
        let _ = embedder.split(&small).unwrap();

        let t1 = Instant::now();
        let c1 = embedder.split(&small).unwrap();
        let d1 = t1.elapsed();

        let t2 = Instant::now();
        let c2 = embedder.split(&large).unwrap();
        let d2 = t2.elapsed();

        assert_eq!(c1.concat(), small);
        assert_eq!(c2.concat(), large);
        assert!(c2.len() >= c1.len() * 4);
        // 8x input length must stay well below 64x (quadratic) even under noisy scheduling.
        let ratio = d2.as_secs_f64() / d1.as_secs_f64().max(0.001);
        assert!(
            ratio < 32.0,
            "expected near-linear split time: 8x text took {d2:?} vs {d1:?} (ratio {ratio:.1})"
        );
    }

    #[test]
    fn deadline_unload_reload_and_missing_model_errors() {
        let (embedder, _) = tiny_embedder("tiny-bert", true);
        let expired = Instant::now()
            .checked_sub(Duration::from_secs(1))
            .unwrap_or_else(Instant::now);
        assert_eq!(
            embedder.embed(EmbedKind::Query, &["hello"], expired),
            Err(EmbedError::DeadlineExceeded)
        );

        let deadline = Instant::now() + Duration::from_secs(30);
        let v1 = embedder
            .embed(EmbedKind::Query, &["hello"], deadline)
            .unwrap();
        {
            let guard = embedder.state.lock().unwrap();
            assert!(guard.model.is_some());
            assert!(guard.tokenizer.is_some());
        }
        embedder.unload();
        {
            let guard = embedder.state.lock().unwrap();
            assert!(guard.model.is_none());
            assert!(guard.tokenizer.is_none());
        }
        let v2 = embedder
            .embed(EmbedKind::Query, &["hello"], deadline)
            .unwrap();
        assert!(cosine(&v1[0], &v2[0]) >= 0.99999);

        let tmp = tempfile::tempdir().unwrap();
        let e5 = crate::catalog::find("multilingual-e5-small").unwrap();
        let missing = LocalEmbedder::new(tmp.path(), e5);
        assert_eq!(
            missing.embed(EmbedKind::Query, &["hello"], deadline),
            Err(EmbedError::ModelMissing)
        );
        assert_eq!(missing.split("hello"), Err(EmbedError::ModelMissing));

        // Wrong file size triggers ModelInvalid without attempting mmap.
        let bad_dir = tmp.path().join(e5.name);
        fs::create_dir_all(&bad_dir).unwrap();
        fs::write(bad_dir.join("config.json"), b"{}").unwrap();
        fs::write(bad_dir.join("tokenizer.json"), b"{}").unwrap();
        fs::write(bad_dir.join("model.safetensors"), b"bad").unwrap();
        assert!(matches!(
            missing.embed(EmbedKind::Query, &["hello"], deadline),
            Err(EmbedError::ModelInvalid {
                reason: "file_size_mismatch"
            })
        ));
    }

    #[test]
    fn tokenizer_baked_in_padding_and_truncation_are_disabled() {
        let tmp = tempfile::tempdir().unwrap();
        let src = fixture_dir("tiny-bert");
        for name in ["config.json", "model.safetensors"] {
            fs::copy(src.join(name), tmp.path().join(name)).unwrap();
        }
        let mut tk_json: serde_json::Value =
            serde_json::from_slice(&fs::read(src.join("tokenizer.json")).unwrap()).unwrap();
        tk_json["truncation"] = serde_json::json!({
            "direction": "Right",
            "max_length": 4,
            "strategy": "LongestFirst",
            "stride": 0
        });
        tk_json["padding"] = serde_json::json!({
            "strategy": { "Fixed": 4 },
            "direction": "Right",
            "pad_to_multiple_of": null,
            "pad_id": 1,
            "pad_type_id": 0,
            "pad_token": "<pad>"
        });
        fs::write(
            tmp.path().join("tokenizer.json"),
            serde_json::to_vec(&tk_json).unwrap(),
        )
        .unwrap();

        let reference: serde_json::Value =
            serde_json::from_slice(&fs::read(src.join("reference.json")).unwrap()).unwrap();
        let spec = EmbedSpec {
            provider: "builtin".to_owned(),
            model: "tiny-bert".to_owned(),
            revision: "fixture".to_owned(),
            dimensions: 32,
            max_tokens: 128,
            query_prefix: "query: ".to_owned(),
            document_prefix: "passage: ".to_owned(),
            pooling: Pooling::Mean,
        };
        let embedder = LocalEmbedder::from_test_dir(
            tmp.path().to_path_buf(),
            ModelArchitecture::Bert,
            ModelDType::F32,
            spec,
            true,
        );
        let case0 = &reference["cases"][0];
        let ref_vec = json_f32_vec(&case0["query"]["vector"]);
        let got = embedder
            .embed(
                EmbedKind::Query,
                &[case0["text"].as_str().unwrap()],
                Instant::now() + Duration::from_secs(30),
            )
            .unwrap()
            .remove(0);
        assert!(cosine(&got, &ref_vec) >= 0.9999);
    }

    #[cfg(unix)]
    #[test]
    fn load_rejects_symlink_models_dir() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let e5 = crate::catalog::find("multilingual-e5-small").unwrap();
        let real_models = tmp.path().join("outside-models");
        let real_model_dir = real_models.join(e5.name);
        fs::create_dir_all(&real_model_dir).unwrap();
        for file in e5.files {
            let f = fs::File::create(real_model_dir.join(file.name)).unwrap();
            f.set_len(file.size).unwrap();
        }

        let models_link = tmp.path().join("models");
        symlink(&real_models, &models_link).unwrap();

        let embedder = LocalEmbedder::new(&models_link, e5);
        assert_eq!(
            embedder.split("hello"),
            Err(EmbedError::ModelInvalid {
                reason: "models_dir_unsafe"
            })
        );
        assert_eq!(
            embedder.embed(
                EmbedKind::Query,
                &["hello"],
                Instant::now() + Duration::from_secs(5),
            ),
            Err(EmbedError::ModelInvalid {
                reason: "models_dir_unsafe"
            })
        );
    }
}
