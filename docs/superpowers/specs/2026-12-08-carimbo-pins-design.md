# Carimbo das peças vivas (card 11)

## Intenção
No passeio pelo canvas, os pins só mudam de lugar, mas cada quadro grava e rasteriza o desenho inteiro deles no Vello (14,2 ms contra 5,3 ms sem pins; 40 fps contra 92). Meta: passeio a 80+ fps na iGPU (LP lo9lxwm6).

## Abordagens
- **Escolhida — comparação automática:** cada peça viva (`Piece::Node`) é rasterizada uma vez numa textura do tamanho dela. A cada quadro, o desenho novo é comparado ao carimbado descontando a translação; igual → desenha a textura na posição nova; diferente → carimba de novo.
- Descartada — o app avisa quando é só movimento: depende de marcar cada caso no app.
- Descartada — ir direto ao compositor de quads (card 12): não tira o custo de rasterizar o pin; o card 12 vem depois e se apoia no carimbo.

## Desenho
- Normalização: a translação do primeiro comando da peça vira a origem; todos os comandos são reescritos relativos a ela. Peça igual = comandos normalizados iguais (`RenderCommand: PartialEq`).
- A textura guarda a fração de pixel da origem; deslocamento inteiro dá pixel idêntico; fracionário amostra entre pixels.
- Os limites da textura vêm dos limites dos comandos da peça (sem o recorte da janela). As camadas abertas em volta da peça (recortes) ficam fora da textura e envolvem a imagem.
- Peças de widget (`Piece::Widget`) não são carimbadas.
- `BLITZ_STAMPS=0` desliga o carimbo.
- Revisto na execução: a normalização usa a transformação inteira do primeiro comando (escala também), porque no zoom os pins mudam de escala. Imagem escalada usa amostragem suave; ao parar, ou com razão fora de 0,5–2, carimba de novo.
- Revisto na execução: cada peça guarda uma área fixa no atlas (25% de folga); só as áreas que mudaram são limpas e redesenhadas (`ClearSettings::Rects`). Sem espaço → atlas refeito inteiro.
- Achado na execução: o maior custo era a camada de recorte do canvas, fechada e reaberta ~125 vezes por quadro. O quadro agora vira uma lista só e `merge_layers` remove os pares fecha/reabre da mesma camada.

## Verificação
- Teste de pixels: carimbo vs desenho direto, deslocamento inteiro, igual ao pixel.
- `BLITZ_FRAME_TRACE` no passeio, iGPU: Vello perto de 5,3 ms.

## Fica para quem constrói
Formato do cache (por `NodeId`), descarte de carimbos de peças que sumiram, limite de tamanho de textura.
