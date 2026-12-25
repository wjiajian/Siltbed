"""Builds the tiny random models used by the tests of siltbed-embed, with reference vectors.

Run with `transformers`, `tokenizers`, `torch` and `safetensors` installed:
    python make_fixtures.py
The weights are random and the sentences are made up; nothing here comes from a real model.
"""
import json, os
import torch
from tokenizers import Tokenizer, decoders, models, normalizers, pre_tokenizers, processors, trainers
from transformers import BertConfig, BertModel, Qwen3Config, Qwen3Model
from safetensors.torch import save_file

HERE = os.path.dirname(os.path.abspath(__file__))
TEXTS = [
    "The daemon owns the only write connection to the database.",
    "数据库迁移失败时先做一份备份，再检查版本号。",
    "fn main() { println!(\"hello, 世界\"); }",
    "为什么把端口从 8080 改成 9090？",
    "naïve café ✅",
    "a",
]
CORPUS = TEXTS * 20


def write(name, model, config, tok, prefixes, pool, max_tokens):
    d = os.path.join(HERE, name)
    os.makedirs(d, exist_ok=True)
    save_file({k: v.contiguous().clone() for k, v in model.state_dict().items() if "position_ids" not in k},
              os.path.join(d, "model.safetensors"))
    json.dump(config, open(os.path.join(d, "config.json"), "w"), indent=1)
    tok.save(os.path.join(d, "tokenizer.json"), pretty=False)
    out = []
    for text in TEXTS:
        row = {"text": text}
        for kind, prefix in prefixes.items():
            ids = tok.encode(prefix + text).ids
            assert len(ids) <= max_tokens, (name, len(ids))
            with torch.no_grad():
                h = model(input_ids=torch.tensor([ids])).last_hidden_state[0]
            v = torch.nn.functional.normalize(pool(h), dim=0)
            row[kind] = {"ids": ids, "vector": [round(x, 7) for x in v.tolist()]}
        out.append(row)
    json.dump({"max_tokens": max_tokens, "prefixes": prefixes, "cases": out},
              open(os.path.join(d, "reference.json"), "w"), ensure_ascii=False)
    print(name, {f: os.path.getsize(os.path.join(d, f)) for f in sorted(os.listdir(d))}, max(len(r["query"]["ids"]) for r in out))


torch.manual_seed(1)
t = Tokenizer(models.Unigram())
t.normalizer = normalizers.NFKC()
t.pre_tokenizer = pre_tokenizers.Metaspace()
t.train_from_iterator(CORPUS, trainers.UnigramTrainer(vocab_size=200, special_tokens=["<s>", "<pad>", "</s>", "<unk>"], unk_token="<unk>"))
t.post_processor = processors.TemplateProcessing(single="<s> $A </s>", special_tokens=[("<s>", 0), ("</s>", 2)])
t.decoder = decoders.Metaspace()
c = dict(model_type="bert", vocab_size=t.get_vocab_size(), hidden_size=32, num_hidden_layers=2, num_attention_heads=4,
         intermediate_size=64, hidden_act="gelu", hidden_dropout_prob=0.0, attention_probs_dropout_prob=0.0,
         max_position_embeddings=128, type_vocab_size=2, initializer_range=0.2, layer_norm_eps=1e-12, pad_token_id=0,
         position_embedding_type="absolute", use_cache=True, classifier_dropout=None)
write("tiny-bert", BertModel(BertConfig(**c), add_pooling_layer=False).eval(), c, t,
      {"query": "query: ", "document": "passage: "}, lambda h: h.mean(0), 128)

torch.manual_seed(2)
t = Tokenizer(models.BPE())
t.normalizer = normalizers.NFC()
t.pre_tokenizer = pre_tokenizers.ByteLevel(add_prefix_space=False)
t.train_from_iterator(CORPUS, trainers.BpeTrainer(vocab_size=320, special_tokens=["<|endoftext|>"], initial_alphabet=pre_tokenizers.ByteLevel.alphabet()))
t.post_processor = processors.TemplateProcessing(single="$A <|endoftext|>", special_tokens=[("<|endoftext|>", 0)])
t.decoder = decoders.ByteLevel()
c = dict(model_type="qwen3", vocab_size=t.get_vocab_size(), hidden_size=32, intermediate_size=64, num_hidden_layers=2,
         num_attention_heads=4, head_dim=8, attention_bias=False, num_key_value_heads=2, max_position_embeddings=32768,
         sliding_window=None, max_window_layers=2, tie_word_embeddings=True, rope_theta=1000000, rms_norm_eps=1e-6,
         use_sliding_window=False, hidden_act="silu", initializer_range=0.2)
m = Qwen3Model(Qwen3Config(**{**c, "attn_implementation": "eager"})).eval()
write("tiny-qwen3", m, c, t, {"query": "Instruct: find notes\nQuery:", "document": ""}, lambda h: h[-1], 256)
