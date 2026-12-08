# Carimbo das peças vivas — plano

> Execução inline nesta sessão (superpowers:executing-plans). Passos com `- [ ]`.

**Goal:** peça viva que só mudou de lugar é desenhada como imagem já rasterizada, não regravada no Vello.

**Architecture:** `paint_pieces` passa a dizer quantos comandos de abertura cercam cada peça e se ela é carimbável (`Piece::Node`). O `render_retained` normaliza o miolo de cada peça carimbável (translação do primeiro comando vira origem), compara com o carimbo guardado no mesmo índice e, se igual, desenha um recorte de um atlas (textura do tamanho da janela) com `brush_transform`. Se algum carimbo mudou, o atlas inteiro é refeito numa passada.

**Tech Stack:** Rust, anyrender 0.15 (`RenderCommand: PartialEq`), vello_gpu (fork em `third_party/anyrender_vello_gpu`), wgpu.

**Spec:** `docs/superpowers/specs/2026-12-08-carimbo-pins-design.md`

## Global Constraints
- Build com `CARGO_TARGET_DIR=$S/prof-target`; nunca `cargo fmt --all`.
- no-excuses: só doc comment de função/tipo, comportamento completo.
- `BLITZ_STAMPS=0` desliga o carimbo (peças voltam ao caminho atual).
- Commits só no branch `canvas` do fork; push só `git push -q fork canvas`.

## Review Focus
- Peça maior que o espaço livre do atlas → desenhada direto, sem quebrar o quadro.
- Peça que muda todo quadro (animação dentro do pin) → refaz o atlas todo quadro; não pode ficar mais lenta que hoje além do custo de uma passada: se a mesma peça muda 3 quadros seguidos, deixa de ser carimbada até o próximo `statics_changed`.
- Peça que some (lista de peças menor) → carimbo descartado.
- Mudança de tamanho da janela → atlas recriado.
- Deslocamento fracionário → amostragem `Low` (vizinho mais próximo); deslocamento inteiro igual ao pixel (teste da Task 2).

---

### Task 1: peças com abertura e marca de carimbo

**Files:**
- Modify: `packages/blitz-paint/src/retained.rs` (`paint_pieces`)
- Modify: `packages/blitz-paint/src/lib.rs` (export)
- Modify: `packages/blitz-shell/src/window.rs` (`RetainedRender::render_retained`, chamada)
- Modify: `packages/dioxus-native/src/dioxus_renderer.rs` (forward)
- Modify: `third_party/anyrender_vello_gpu/src/wgpu/window_renderer.rs` (assinatura)

**Interfaces:**
- Produces: `pub struct PaintedPiece { pub scene: Scene, pub open: usize, pub stamp: bool }` em blitz-paint; `paint_pieces(...) -> Vec<PaintedPiece>` (`open` = comandos de abertura no início, e o mesmo número de `PopLayer` no fim; `stamp` = `Piece::Node`).
- Produces: `render_retained(&mut self, statics: &[&Scene], statics_changed: bool, pieces: &[(&Scene, usize, bool)])`.

- [ ] Mudar tipos e chamadas; comportamento igual (renderer ignora `open`/`stamp`).
- [ ] `cargo build` do app (`--features native --bin native --config $S/vendor-patch.toml`) passa.
- [ ] Commit `refactor(paint): peças dizem abertura e se são carimbáveis`.

### Task 2: normalização e matemática do carimbo (puro + pixel)

**Files:**
- Create: `third_party/anyrender_vello_gpu/src/wgpu/stamp.rs`
- Test: `third_party/anyrender_vello_gpu/tests/stamp.rs`

**Interfaces:**
- Produces: `pub fn normalize(commands: &[RenderCommand]) -> Option<(Vec2, Vec<RenderCommand>)>` — origem = translação do primeiro comando com transform; cada transform (comando, clip de layer, glyph run, box shadow) vira `translate(-origem) * t`. `None` se não há comando com transform.
- Produces: `pub fn bounds(commands: &[RenderCommand]) -> Option<kurbo::Rect>` — caixa em pixels dos comandos normalizados (mesma regra de crescimento do `coverage`: traço +largura, glyph +2×fonte, sombra +offset+spread+3σ), arredondada para fora, +1 px de margem.
- Produces: `pub struct Shelf` com `fn place(&mut self, w: u32, h: u32) -> Option<(u32, u32)>` — empacotamento em prateleiras dentro de `(largura, altura)`.

- [ ] Teste `normalize_ignores_translation`: a mesma cena gravada com `Affine::translate((10,20))` e `((137.5, 4))` normaliza para comandos iguais; origens `(10,20)` e `(137.5,4)`.
- [ ] Teste `normalize_detects_change`: cor de um fill diferente → comandos diferentes.
- [ ] Teste `shelf_places_and_refuses`: atlas 100×100: `place(60,40)`→`(0,0)`, `place(50,40)`→`(0,40)`(nova prateleira), `place(200,10)`→`None`.
- [ ] Teste GPU `stamp_matches_direct_draw` (padrão de `tests/anti_aliasing.rs`, pula sem GPU): texto+fill+sombra a `(20,30)` desenhados direto vs miolo normalizado rasterizado num atlas 64×64 em `(3,5)` e desenhado com `ImageBrush` + `brush_transform = translate(origem - slot - frac)`; pixels iguais.
- [ ] Implementar `stamp.rs` até passar; commit `feat(vello_gpu): normalização e atlas do carimbo`.

### Task 3: carimbo no `render_retained`

**Files:**
- Modify: `third_party/anyrender_vello_gpu/src/wgpu/window_renderer.rs`

**Interfaces:**
- Consumes: `normalize`, `bounds`, `Shelf` (Task 2); `pieces: &[(&Scene, usize, bool)]` (Task 1).
- Produces: `struct StampCache { size: (u32,u32), view: TextureView, id: ResourceId, slots: Vec<Option<Stamp>> }`, `struct Stamp { commands: Vec<RenderCommand>, frac: Vec2, slot: kurbo::Rect, changes: u8 }` em `ActiveRenderState`.

- [ ] Por peça carimbável: normaliza o miolo (`commands[open..len-open]`); igual ao slot k → reusa; diferente → marca atlas sujo (`changes += 1`; com 3 mudanças seguidas a peça fica direta até `statics_changed`).
- [ ] Atlas sujo: reempacota todas as peças carimbáveis com `Shelf`, rasteriza cada miolo em `translate(slot.origin + frac - bounds.origin)` numa passada `render_to_view` (base transparente).
- [ ] No quadro: comandos de abertura, depois `fill` do retângulo `slot` deslocado com `ImageBrush{id, Low}` e `brush_transform`, depois os `PopLayer`; peça sem slot → `replay` como hoje.
- [ ] `BLITZ_STAMPS=0` → caminho atual.
- [ ] Build do app; commit `feat(vello_gpu): carimbo das peças vivas`.

### Task 4: medição

- [ ] Passeio na LP lo9lxwm6, iGPU, `BLITZ_FRAME_TRACE=1`, com e sem `BLITZ_STAMPS=0`; anotar fps e ms do Vello no card 11.
- [ ] Prints lado a lado (carimbo vs direto) para conferir; push `git push -q fork canvas`.
