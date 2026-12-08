# Vidro na GPU (backdrop-filter)

## Intenção
O canvas não desenha o desfoque do vidro (`backdrop-filter`): nem o `vello_cpu` nem o Vello GPU o implementam. A LP do AnyBoard tem 6 vidros e aparece sem desfoque. Meta: o vidro igual ao do navegador, sem pôr o desfoque na CPU, que já é o gargalo das telas animadas.

## Abordagens
- **Escolhida — folhas por vidro + `backdrop-filter` no nosso Vello GPU:** a CPU corta a pintura de cada tela em cada vidro; o compositor de quads borra, na GPU, o que já desenhou no recorte do vidro e segue. Mantém a repintura parcial e tira o desfoque da CPU.
- Testada e descartada — Skia: desenha o vidro certo, mas leva 9,9 ms por quadro na GPU (1440×900, Intel) contra 5,9 ms do Vello, e traz 83 MB de C++. Na CPU, 63 ms.
- Descartada — modo de camadas do probe no app: reconstrói as camadas ~50 vezes em 10 s nessas páginas e recusa a LP.
- Descartada — desfoque na CPU: mais carga no gargalo.

## Desenho
- **Folhas:** a cena de uma tela vira uma lista ordenada de folhas. A folha 0 vai até a abertura do primeiro vidro (`PushLayer` com `backdrop_filter`); a folha *i* vai do vidro *i* até a abertura do vidro *i+1*. As camadas abertas no ponto do corte fecham no fim da folha e reabrem no começo da seguinte (como em `record_layers`). Cada vidro guarda o recorte (retângulo e raio de canto), o desvio do desfoque e a matriz de cor opcional (`blur()` e `blur() saturate()`). Outro filtro de fundo não corta a folha e o vidro sai sem desfoque, como hoje.
- **Rasterização:** a folha 0 é opaca, sobre o branco da página; as outras são transparentes e ficam do tamanho dos limites dos seus comandos dentro da peça visível. Cada folha tem a própria repintura parcial (`damage::changed_area` e `repaint` por folha). Uma mudança sob o vidro repinta só a folha de baixo; a GPU borra de novo.
- **Cena do quadro:** desenha a folha 0; para cada vidro, abre uma camada com o recorte do vidro e o `backdrop_filter` dele (recorte e desvio levados à escala da câmera), desenha a folha seguinte e fecha.
- **Compositor de quads:** `quads()` aceita a camada com `backdrop_filter` de desfoque gaussiano (com ou sem matriz de cor) e recorte retangular ou retangular de cantos arredondados. Na lista, ela vira um passo de fundo. O `QuadRenderer` desenha os quads anteriores, copia a área do recorte mais 3σ, aplica o desfoque separável em dois passes (o shader do `anim_probe`, com recorte de canto arredondado no segundo) e continua. A superfície da janela (e a textura intermediária, quando existe) passa a pedir `COPY_SRC` quando o adaptador suporta; sem suporte, o vidro sai sem desfoque.
- **Quadro que não cabe nos quads** (texto acima de 100%, peças com glifos): o Vello desenha o quadro em partes cortadas nos vidros (o mesmo corte das folhas, `quads::cut`); entre uma parte e a seguinte, o mesmo passo de fundo do compositor borra o que já foi desenhado.
- **Telas paradas:** as peças assadas (`bake_piece`) passam pelo mesmo corte. As folhas de uma tela são desenhadas por índice, em todas as faixas: a folha 0 de todas as faixas, o vidro 1, a folha 1 de todas as faixas, e assim por diante, para o desfoque ler a tela inteira já desenhada embaixo. A miniatura `TINY` fica sem desfoque.
- Página sem vidro: uma folha só, igual a hoje.

## Verificação
- Teste do corte: folhas desenhadas em ordem com o vidro sem filtro dão os mesmos pixels que a cena inteira.
- Teste do desfoque: imagem do compositor contra um desfoque gaussiano de referência na CPU, tolerância de 2/255 por canal.
- Medição na Intel, faixa do demo da LP do AnyBoard: o quadro animado continua a 60 fps, e o custo de GPU do vidro aparece no `BLITZ_FRAME_TRACE`.
- Print do canvas com o vidro borrado, comparado ao Chrome.

## Fica para quem constrói
Nome e formato do tipo da folha, reuso das texturas de cópia entre quadros, vidros aninhados (cada um borra o que veio antes dele, na ordem).
