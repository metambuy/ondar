# Ondar, versão de teste

Obrigado por experimentares. O Ondar é um pequeno leitor de rádio que vive na barra de menus: escolhes um país, escolhes uma estação, ouves. É um projeto de Martín Vieira, construído durante um estágio na CrabNebula. Esta é uma versão de teste inicial, por isso a tua tarefa é usá-lo como uma app normal e dizer-me o que é incómodo, o que está partido e o que falta.

## O que precisas

Um Mac com Apple Silicon (M1 ou posterior) com macOS 12 ou mais recente. Os Mac com Intel não são suportados nesta versão. Para confirmar, abre o menu Apple e escolhe Acerca deste Mac: deve dizer Chip: Apple M1 (ou M2, M3, M4).

## Instalação

1. Descarrega o Ondar a partir de https://cdn.crabnebula.app/download/metambuy/ondar/latest/platform/dmg-aarch64.
2. Abre o DMG e arrasta o Ondar para Applications. Faz isto antes do primeiro arranque; é importante para as atualizações mais tarde.
3. Abre o Ondar a partir de Applications. Não há ícone na Dock nem janela: procura o ícone do Ondar na barra de menus, no canto superior direito do ecrã, e clica nele. O macOS não deve mostrar nenhum aviso de segurança; se mostrar, para e diz-me, isso é um erro meu.

## O que funciona

Lista de países, lista de estações com pesquisa, reproduzir e pausar, volume, favoritos e recentes, o título da faixa em direto quando a estação o envia, e uma vista expandida com um mapa do país selecionado que mostra onde estão as estações. Para pesquisar as estações de todos os países, clica na lupa ao lado do país ou começa simplesmente a escrever; o botão a seguir ao campo limita a pesquisa ao país selecionado, e Esc fecha-a. A primeira pesquisa descarrega o diretório de estações uma vez (cerca de 80 MB) e depois, no máximo, uma vez por semana; até chegar, só se pesquisa no país selecionado. «No country», no fim da lista de países, reúne as estações que não indicam nenhum. A estrela ao lado do nome da estação que está a tocar marca-a como favorita. Clica num ponto do mapa para filtrar a lista para esse lugar. A tecla multimédia de reproduzir e pausar e a Central de controlo funcionam depois de tocares uma estação desde que abriste o Ondar.

## O que ainda não existe (não precisas de reportar isto)

Nos países pequenos (Bélgica, Suíça, Malta, a maioria das ilhas) o mapa amplia pouco ou nada; um botão − ou + a cinzento indica que chegou ao limite. As teclas multimédia de seguinte e anterior ainda não fazem nada, e as teclas de volume mudam o volume do Mac, não o controlo do Ondar. Se os teus auscultadores ou a tua coluna se desligarem enquanto uma estação toca, o Ondar faz pausa; carrega em reproduzir para continuar nas colunas do Mac. Ao ligar uns auscultadores à entrada de jack enquanto toca, o som pára uns três segundos e depois continua neles. Não há temporizador para adormecer. O ícone da barra de menus não se anima durante a reprodução. Algumas emissões não vão tocar: as emissões HE-AAC v2 e Opus, e algumas estações cuja emissão está simplesmente em baixo. Quando uma emissão falha, a app diz; se não disser, diz-me tu.

Um problema conhecido, visto no meu Mac e ainda sem explicação: logo depois de escolheres um país, pode acontecer que escrever na pesquisa não faça nada e que as letras vão para a app que estavas a usar antes. Fecha o painel e volta a abri-lo. Se te acontecer, diz-me que app era.

## O que quero saber

Tudo o que te confundiu, tudo o que se partiu, tudo o que esperavas e não encontraste. Três linhas chegam: o que fizeste, o que esperavas, o que aconteceu. Uma captura de ecrã ajuda. Envia pelo mesmo canal por onde te enviei isto.

## O ficheiro de registo

Só se eu pedir, ou se algo se partir mesmo, anexa o registo de hoje: no Finder carrega em Cmd+Shift+G e cola `~/Library/Logs/eu.ondar.radio/`. O ficheiro chama-se `ondar.<data>.log`. Contém nomes de estações e endereços de emissão, e nada mais sobre ti.

## Atualizações

Quando houver uma versão nova pronta, aparece um botão azul no fundo do painel: "Update to" e a versão nova. Clica nele; a app substitui-se a si própria e volta a abrir. Só funciona se o Ondar estiver em Applications (passo 2). Nas versões anteriores à 0.1.2 é, em vez disso, uma linha de texto cinzento que termina em "Update".

## Privacidade

O que sai do teu Mac:

- As emissões de rádio que ouves. O servidor da estação vê o teu endereço IP, como em qualquer leitor.
- Os pedidos ao diretório de estações, radio-browser.info: listas de países e estações, o diretório completo de estações quando pesquisas (no máximo uma vez por semana; o que escreves não sai do teu Mac) e um «clique» por cada estação que inicias, que o diretório pede às apps para contar audições. O Ondar encontra um servidor do diretório através da resolução de nomes normal do macOS, como as outras apps.
- Uma verificação de atualizações sempre que o Ondar abre, e uma por dia enquanto está aberto, para cdn.crabnebula.app (a CrabNebula aloja as versões do Ondar). Envia a versão que usas e a plataforma do teu Mac (macOS, Apple silicon).

Sem analítica, sem relatórios de falhas, sem conta.

## Para sair

Clica com o botão direito (ou Control-clique) no ícone do Ondar na barra de menus e escolhe Quit Ondar; o painel em si não tem nenhum controlo para sair.

Martín
