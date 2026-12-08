# POC #265 — Gemini Mid-Conversation System Instructions, Mirage (22 MB VLM/OCR) & Unsloth sur `jo3`

## 1. Instructions système mid-conversation (Gemini API `v1beta`)

### Problème résolu
Auparavant, `to_gemini_request` dans `crates/pylos-infrastructure/src/providers/gemini/converters.rs` extrayait **tous** les messages `MessageRole::System` vers le champ racine `system_instruction`. Lorsqu'un agent injectait une directive système en cours de session (après des tours `user`/`assistant`), cela :
1. Déplaçait la directive au début du prompt (perte de l'ordre chronologique des tours) ;
2. Invalidait le *prompt prefix cache* Gemini à chaque changement de règle.

### Implémentation dans `Pylos`
1. **Mode `generateContent` (`to_gemini_request`)** :
   - Les messages `system` initiaux (avant tout tour `user`/`assistant`/`tool`/`function`) restent dans `system_instruction` afin de préserver le *prefix cache*.
   - Les messages `system` *mid-conversation* (après au moins un tour non-système) sont conservés à leur position exacte dans `contents` (`role: "user"`, préfixe `[SYSTEM INSTRUCTION]\n...`), sans modifier `system_instruction`.
2. **Mode natif Gemini `Interactions` API (`v1beta/interactions`)** :
   - Ajout de `GeminiInteractionRequest`, `GeminiInteractionStep` (`system_input`, `user_input`, `model_output`), `to_gemini_interaction_request` et `from_gemini_interaction_response`.
   - Dans `GeminiProvider::complete`, un `session_id` au format `"interaction:<previous_interaction_id>"` (ou `"interaction:new"`) route la requête vers `POST {base_url}/interactions` en mappant les directives mid-conversation vers `{"type": "system_input", "content": [{"type": "text", "text": "..."}]}` tout en conservant `previous_interaction_id` et les métriques de cache (`cached_tokens` → `prompt_cache_hit_tokens`).

---

## 2. Benchmark Mirage (`cactus-compute`, 22 MB VLM/OCR) dans `amaraki-qa`

Tests exécutés dans le namespace QA `amaraki-qa` (pod `qa-mirage-265`, `python:3.11-slim`, nœud `amd64` CPU uniquement, `0` VRAM GPU).

| Métrique | Mesure observée |
| :--- | :--- |
| Installation (`pip install cactus-compute pillow`) | `13.83 s` |
| Cold start (`Mirage()` + téléchargement HF Hub) | `3.494 s` |
| Inférence à froid (`describe()` sur PNG `640x240`) | `2.039 s` |
| Inférence à chaud (`describe()`, 2 runs) | `1925.4 ms` / `2489.2 ms` |
| Mémoire RSS pic (`ru_maxrss`) | `191.82 MiB` |
| Empreinte cache disque (`/root/.cache`) | `87.37 MB` |
| Clés JSON structurées retournées | `scene`, `objects`, `regions`, `text`, `relations`, `events`, `reasoning` |

### Qualité OCR sur image synthétique (`INVOICE #265` / `CLIENT: PYLOS GATEWAY` / `TOTAL: 149.99 EUR`)
- `"INVOICE #265"` (score `0.79`)
- `"CLIENT: PYLOsGATEWAY"` (score `0.728` — léger artefact de casse/espacement sur petite police bitmap)
- `"TOTAL: 149.99 EUR"` (score `0.794`)

### Conclusion Mirage
- **Atout majeur** : empreinte mémoire très faible (`~192 MiB` RSS, `0` VRAM GPU) et sortie JSON structurée multi-tâche (scène, bounding boxes, masques de segmentation, OCR) exploitable directement par un LLM texte via `Pylos`.
- **Limite** : latence CPU ~`2 s` par image sur nœud générique et légers artefacts OCR sur petites polices ; à utiliser en pré-traitement / routage léger, en gardant `docling` ou un VLM GPU (`gemma4:e2b` / `llava`) pour l'OCR critique de factures.

---

## 3. État Unsloth / Modèles locaux (Gemma 4 / Qwen) sur `jo3` (`vm169`)

Inspection du nœud GPU `vm169` (`nvidia.com/gpu: 1`, `8` vCPU, `30.8 GiB` RAM) :
- `ollama` (`http://ollama.ollama.svc:11434`) sert déjà : `gemma4:e2b`, `gemma4:12b`, `llava:latest`, `qwen2.5-coder:3b`, `deepseek-coder-v2:16b`.
- `lemonade-jo3` (`http://lemonade.lemonade.svc:13305/v1`) et `lemonade-optimus` (`192.168.0.58:13305/v1`) sont déjà configurés dans `pylos-dev` (`Gemma-4-E4B-it-GGUF`, `Qwen3.5-9B-GGUF`, `DeepSeek-Qwen3-8B-GGUF`).
- **Recommandation** : `vm169` ne disposant que d'un seul GPU déjà partagé (`ollama`, `lemonade`, `whisperx`, `moshi`), un serveur Unsloth permanent entrerait en contention VRAM. Unsloth doit être utilisé en job ponctuel de quantification/fine-tuning GGUF dont les poids sont ensuite servis par `ollama` ou `lemonade`, tandis que Mirage peut tourner sur n'importe quel nœud CPU (`~192 MiB` RSS).
