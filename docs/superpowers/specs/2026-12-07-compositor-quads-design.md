# Frente 1: montagem do quadro sem Vello (compositor de quads)

## Intenção

O app deve ficar absurdamente leve nas animações, no arrasto e no zoom. Hoje, no passeio, cada quadro gasta ~13 ms de pintura, medidos com `log_frame_times`:

- ~8,5 ms: o processador traduz a cena inteira para o Vello (`cmd`);
- ~3,5 ms: o Vello prepara a GPU (`render`);
- <1 ms: a GPU mostra o quadro.

A cena desse quadro é quase só imagens prontas: as camadas estáticas da UI e os pedaços das telas. Ela já não precisa de rasterização vetorial.

## Objetivos

- O arrasto e o zoom do quadro chegam ao teto da tela (144 Hz) na GPU integrada.
- A pintura do passeio cai de ~13 ms para ~1–2 ms.
- O quadro parado com animação cai de ~4 ms para <1 ms.
- O resultado é visualmente igual ao de hoje.

## Fora do escopo

- Animações direto na GPU (frente 2).
- Orçamento de animação por tela (frente 3).

## Anti-objetivos

- Diferença visível de imagem em relação ao caminho Vello.
- Quebrar a build wasm.
- Piorar o caso em que a cena tem texto ou vetor vivo: esse caso continua no Vello, como hoje.

## Abordagens consideradas

1. **Compositor de quads dentro de `render_retained` (escolhida).** Antes de chamar o Vello, uma função tenta traduzir o quadro inteiro para uma lista de quads:
   - estáticas e peças, na ordem;
   - `Fill` com imagem ou recurso sobre um retângulo, com qualquer transformação afim;
   - `Fill` de cor sólida sobre um retângulo;
   - `PushClipLayer` retangular alinhado aos eixos, que vira recorte da GPU (scissor);
   - `PopLayer`.

   Se tudo couber, um único passe wgpu desenha os quads com mistura de alfa pré-multiplicado e pula o Vello. Se qualquer comando não couber (texto, curva, borda, sombra, máscara, recorte arredondado), o quadro inteiro segue pelo Vello, como hoje. É a menor mudança: um ponto só, com uma volta segura.
2. **Camada de composição no `blitz-shell`/board.** O board desenharia suas texturas por conta própria, fora da cena do anyrender. É mais rápido no papel, mas exige uma API nova entre o widget e o renderizador e não cobre as camadas estáticas da UI.
3. **Otimizar o Vello por dentro** (cache de strips, imagens). Dá ganhos menores, mexe em código de terceiros e não remove o custo fixo por quadro.

## Decisões

- O caminho rápido vive em `third_party/anyrender_vello_gpu` (`render_retained`).
- O alvo é o mesmo view em que o Vello renderiza hoje, antes do blit/present.
- As texturas das imagens ficam num cache próprio, com chave pelo id do blob da `ImageData` e envio uma vez só. Recursos (`ResourceId`) usam as views que já estão em `texture_bindings`.
- Amostragem linear. O board já escolhe o nível de textura perto do zoom.
- Bind group por textura, em cache. Um draw por quad: algumas centenas por quadro é barato.
- Variável de ambiente `BLITZ_QUADS=0` desliga o caminho rápido, para comparar e para voltar atrás.

## Para quem for construir

- Formato exato do vértice e do shader.
- Política de despejo do cache de texturas: começar sem limite e medir.
- Como o recorte se combina com a transformação: só recorte alinhado aos eixos vira scissor; qualquer outro manda para o Vello.

## Verificação

- Teste que pinta a mesma cena pelo caminho rápido e pelo Vello e compara os pixels, com tolerância de 1–2 níveis por canal por causa da amostragem.
- Bench parado e passeio na iGPU, antes e depois, com `BLITZ_FRAME_TRACE`.

## O que mudou na execução (2026-12-08)

- O caminho de quads entrou no fim de `render_retained`, depois do carimbo e do `merge_layers`: o quadro mesclado vira quads ou vai inteiro para o Vello. Recorte retangular vira interseção na CPU (não scissor), e a borda usa cobertura analítica no shader, para casar com o antisserrilhado do Vello.
- Teste de pixels quads × Vello: diferença máxima de 1 nível por canal. No app, print pelos quads × Vello: máximo de 2 níveis em 3 pixels.
- Tentativa descartada: rasterizar a cada quadro, com o Vello, as peças vivas que não viram quad, num atlas à parte. Esse passe custou ~3,4 ms por quadro, mais que o quadro inteiro pelo Vello.
- Medida no passeio da iGPU, com a interface parada: 154 → 170–186 fps; pintura 4,1 → 3,2–3,7 ms. Com a bolinha "asking" animando, nada muda (o quadro segue no Vello).
- O que ainda barra os quads no fluxo: a peça viva do mundo (`div.world`) mistura rótulos de tamanho fixo com molduras que escalam, então não há carimbo único para ela (card 13).
