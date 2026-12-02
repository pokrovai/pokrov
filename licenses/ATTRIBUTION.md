# NER model attributions

The `pokrov-ner-models-<tag>.tar.gz` release archive contains the ONNX exports
of the following models. The model cards declare the licenses below; no
separate LICENSE files are published in the upstream repositories, so the
copyright lines in the accompanying license texts use the Hugging Face author
handles.

| Model | Hugging Face URL | Revision | License | Base model | Base license |
|-------|------------------|----------|---------|------------|--------------|
| `dslim/bert-base-NER` | https://huggingface.co/dslim/bert-base-NER | `d1a3e8f13f8c3566299d95fcfc9a8d2382a9affc` | MIT | `google-bert/bert-base-cased` | Apache-2.0 |
| `r1char9/ner-rubert-tiny-news` | https://huggingface.co/r1char9/ner-rubert-tiny-news | `b5bfb41d74e1d0faa24457c7f5ebae834661b138` | MIT | `cointegrated/rubert-tiny2` | MIT |

License texts in this archive:

- `LICENSES/dslim-bert-base-NER-MIT.txt`
- `LICENSES/r1char9-ner-rubert-tiny-news-MIT.txt`
- `LICENSES/cointegrated-rubert-tiny2-MIT.txt` (base model of the RU NER model)
- `LICENSES/bert-base-cased-Apache-2.0.txt` (base model of the EN NER model)
