//! Built-in embedding models pinned by repository, revision, size, and SHA-256.

use siltbed_core::embedding::{EmbedSpec, Pooling};

/// Model architecture supported by [`crate::LocalEmbedder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModelArchitecture {
    Bert,
    Qwen3,
}

/// Tensor precision used when loading model weights.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModelDType {
    F32,
    Bf16,
}

/// One immutable file belonging to a [`BuiltinModel`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ModelFile {
    pub name: &'static str,
    pub size: u64,
    pub sha256: &'static str,
}

/// Static descriptor for a built-in local embedding model.
#[derive(Debug, Clone, Copy)]
pub struct BuiltinModel {
    pub name: &'static str,
    pub repo: &'static str,
    pub revision: &'static str,
    pub architecture: ModelArchitecture,
    pub dtype: ModelDType,
    pub dimensions: usize,
    pub max_tokens: usize,
    pub query_prefix: &'static str,
    pub document_prefix: &'static str,
    pub pooling: Pooling,
    /// Minimum cosine similarity required to enter semantic search; `None` means uncalibrated (§4.6).
    pub similarity_threshold: Option<f64>,
    pub files: &'static [ModelFile],
}

impl PartialEq for BuiltinModel {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
            && self.repo == other.repo
            && self.revision == other.revision
            && self.architecture == other.architecture
            && self.dtype == other.dtype
            && self.dimensions == other.dimensions
            && self.max_tokens == other.max_tokens
            && self.query_prefix == other.query_prefix
            && self.document_prefix == other.document_prefix
            && self.pooling == other.pooling
            && self.similarity_threshold.map(f64::to_bits)
                == other.similarity_threshold.map(f64::to_bits)
            && self.files == other.files
    }
}

impl Eq for BuiltinModel {}

const MODELSCOPE_BASE: &str = "https://modelscope.cn/models";

const E5_SMALL_FILES: &[ModelFile] = &[
    ModelFile {
        name: "config.json",
        size: 655,
        sha256: "69137736cab8b8903a07fe8afaafdda25aac55415a12a55d1bffa9f581abf959",
    },
    ModelFile {
        name: "tokenizer.json",
        size: 17_082_730,
        sha256: "0b44a9d7b51c3c62626640cda0e2c2f70fdacdc25bbbd68038369d14ebdf4c39",
    },
    ModelFile {
        name: "model.safetensors",
        size: 470_641_600,
        sha256: "1a55775f53449dac10a2bcbc312469fac40b96d53198c407081a831f81c98477",
    },
];

const QWEN3_06B_FILES: &[ModelFile] = &[
    ModelFile {
        name: "config.json",
        size: 727,
        sha256: "b5bf1f51fc45be473a54718cef92448d90a1be001bf9b9a44b8c7f10a19feaa9",
    },
    ModelFile {
        name: "tokenizer.json",
        size: 11_423_705,
        sha256: "def76fb086971c7867b829c23a26261e38d9d74e02139253b38aeb9df8b4b50a",
    },
    ModelFile {
        name: "model.safetensors",
        size: 1_191_586_416,
        sha256: "0437e45c94563b09e13cb7a64478fc406947a93cb34a7e05870fc8dcd48e23fd",
    },
];

const BUILTIN_MODELS: &[BuiltinModel] = &[
    BuiltinModel {
        name: "multilingual-e5-small",
        repo: "intfloat/multilingual-e5-small",
        revision: "c86aae44dd61ece026b7d9880f0ebce1f805585d",
        architecture: ModelArchitecture::Bert,
        dtype: ModelDType::F32,
        dimensions: 384,
        max_tokens: 512,
        query_prefix: "query: ",
        document_prefix: "passage: ",
        pooling: Pooling::Mean,
        // Calibrated on real questions; results are recorded in §4.6.
        similarity_threshold: Some(0.87),
        files: E5_SMALL_FILES,
    },
    BuiltinModel {
        name: "qwen3-embedding-0.6b",
        repo: "Qwen/Qwen3-Embedding-0.6B",
        revision: "dd3e37eb506b3addbd930037796e25d349ae9010",
        architecture: ModelArchitecture::Qwen3,
        dtype: ModelDType::Bf16,
        dimensions: 1024,
        max_tokens: 1024,
        query_prefix: "Instruct: Given a question, retrieve past coding conversations and notes that answer it\nQuery:",
        document_prefix: "",
        pooling: Pooling::LastToken,
        // Calibrated on real questions; results are recorded in §4.6.
        similarity_threshold: Some(0.56),
        files: QWEN3_06B_FILES,
    },
];

/// Return all built-in embedding models.
pub fn all() -> &'static [BuiltinModel] {
    BUILTIN_MODELS
}

/// Look up a built-in model by its canonical name.
pub fn find(name: &str) -> Option<&'static BuiltinModel> {
    BUILTIN_MODELS.iter().find(|m| m.name == name)
}

impl BuiltinModel {
    /// Build the comparability specification for vectors produced by this model.
    pub fn spec(&self) -> EmbedSpec {
        EmbedSpec {
            provider: "builtin".to_owned(),
            model: self.name.to_owned(),
            revision: self.revision.to_owned(),
            dimensions: self.dimensions,
            max_tokens: self.max_tokens,
            query_prefix: self.query_prefix.to_owned(),
            document_prefix: self.document_prefix.to_owned(),
            pooling: self.pooling,
        }
    }

    /// Total byte size across all required files of this model.
    pub fn total_bytes(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }

    /// Canonical `ModelScope` download URL for one file of this model.
    pub fn download_url(&self, file: &ModelFile) -> String {
        self.download_url_with_base(MODELSCOPE_BASE, file)
    }

    pub(crate) fn download_url_with_base(&self, base: &str, file: &ModelFile) -> String {
        let trimmed = base.trim_end_matches('/');
        format!(
            "{trimmed}/{}/resolve/{}/{}",
            self.repo, self.revision, file.name
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_entries_have_distinct_specs_and_expected_metadata() {
        let models = all();
        assert_eq!(models.len(), 2);

        let e5 = find("multilingual-e5-small").expect("e5 builtin");
        let qwen = find("qwen3-embedding-0.6b").expect("qwen3 builtin");
        assert!(find("nonexistent").is_none());

        assert_eq!(e5.dimensions, 384);
        assert_eq!(e5.max_tokens, 512);
        assert_eq!(e5.pooling, Pooling::Mean);
        assert_eq!(e5.total_bytes(), 655 + 17_082_730 + 470_641_600);
        assert_eq!(
            e5.download_url(&e5.files[0]),
            "https://modelscope.cn/models/intfloat/multilingual-e5-small/resolve/c86aae44dd61ece026b7d9880f0ebce1f805585d/config.json"
        );

        assert_eq!(qwen.dimensions, 1024);
        assert_eq!(qwen.max_tokens, 1024);
        assert_eq!(qwen.pooling, Pooling::LastToken);
        assert_eq!(qwen.total_bytes(), 727 + 11_423_705 + 1_191_586_416);

        let e5_id = e5.spec().id();
        let qwen_id = qwen.spec().id();
        assert_ne!(e5_id, qwen_id);
        assert_eq!(e5_id.len(), 64);
        assert_eq!(qwen_id.len(), 64);
    }
}
