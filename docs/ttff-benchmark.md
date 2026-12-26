# TTFF torrent: por que o Stremio parece lento e o qBittorrent rápido no “mesmo swarm”

Status: pesquisa + desenho de harness (2026-12-26). Nenhuma crate foi editada
para produzir este documento. Números de terceiros são rotulados por nível de
evidência; o que é inferência está dito como inferência. O benchmark abaixo é
o instrumento para transformar as hipóteses em decisão de engine/tuning.

## TL;DR

1. **“Mesmo swarm” quase nunca é o mesmo experimento.** Mesmo `infoHash` não
   implica mesmo conjunto de peers conectados, mesmo instante, mesma metadata,
   mesmo `fileIdx`, mesmo cache, mesma porta alcançável, mesmo upload
   (reciprocidade/choke) nem mesmo objetivo de download. O qBittorrent otimiza
   *throughput agregado de qualquer peça*; o player otimiza *as próximas peças
   em ordem, antes de um deadline*. Um cliente pode estar baixando a 50 MB/s
   em peças raras e ainda assim não ter a peça 0.
2. **Há um teto duro documentável no perfil Default do Stremio.** Em dumps de
   `server-settings.json` do perfil default (server 4.19/4.20.8) aparecem
   `btMaxConnections: 55`, `btHandshakeTimeout: 20000`,
   `btRequestTimeout: 4000`, `btDownloadSpeedSoftLimit: 2621440` B/s
   (2,5 MiB/s ≈ 21 Mbps) e `btDownloadSpeedHardLimit: 3670016` B/s
   (3,5 MiB/s ≈ **29 Mbps**), `btMinPeersForStable: 5`. O soft limit, segundo
   o blog oficial do Stremio, **para a descoberta de peers** ao ser atingido
   (se `btMinPeersForStable` estiver satisfeito); o hard limit é o teto de
   velocidade. Ou seja: no Default, um stream 4K de 40–80 Mbps *não pode*
   ficar à frente do playhead, por melhor que seja o swarm — e a descoberta
   desliga cedo, com poucos peers. Um platô de download colado em ~29 Mbps é
   a assinatura digital desse perfil.
3. **O qBittorrent parte de outro patamar**: libtorrent maduro, defaults
   reportados de 500 conexões globais / 100 por torrent, DHT+PEX+LSD ligados,
   TCP+µTP, sem limite de velocidade, sessão quente (DHT, peers, metadata e
   resume já resolvidos de execuções anteriores) e, frequentemente, porta
   aberta/UPnP. Comparar o TTFF frio do Stremio com o download quente do
   qBittorrent é comparar largadas diferentes.
4. **Sequencial puro é subótimo para streaming** — a própria documentação do
   libtorrent diz isso: a peça 0 pode ficar presa num peer lento enquanto
   peers rápidos recebem peças posteriores. O mecanismo certo é
   *time-critical com deadlines por peça* (`set_piece_deadline`): os blocos
   mais urgentes ocupam os melhores slots de fila de todos os peers, com
   timeout adaptativo e duplicação (busy requests) quando uma peça atrasa.
   O picker que já existe em `crates/telaneutra-source/src/picker.rs` (zonas
   head/tail/critical/lookahead/background + deadlines por bitrate) está na
   direção certa; o que falta é a engine honrar deadlines de verdade — e é
   exatamente aí que libtorrent e rqbit diferem (ver §5).
5. **A solução superior do telaneutra não é “mais conexões”**, é remover
   estágios: sessão quente e persistente, descoberta paralela de todas as
   fontes, prefetch especulativo orçado (metadata + head/tail) antes do
   clique, leitura in-process sem hop HTTP loopback, picker por deadline com
   janela adaptativa ao tamanho da peça/bitrate, e telemetria local por
   estágio para o usuário ver *onde* está esperando. Detalhe em §6.

## 1. Decomposição do TTFF (onde o tempo vai)

TTFF não é um número, é uma soma de estágios com donos diferentes. Sem
timestamp por estágio, qualquer comparação Stremio×qBittorrent é anedota.

```text
t0 clique
 ├─ t1 stream resolvido (addon respondeu; infoHash/fileIdx/sources conhecidos)
 ├─ t2 engine/sessão pronta (processo do streaming server de pé, settings)
 ├─ t3 primeiro peer descoberto (tracker | DHT | PEX | LSD | cache de peers)
 ├─ t4 primeiro peer conectado + handshake (TCP/µTP, MSE, extended handshake)
 ├─ t5 metadata completa (só magnet/infoHash: BEP 9 ut_metadata) ─┐
 ├─ t6 arquivo selecionado (fileIdx resolvido; geometria conhecida)┘
 ├─ t7 primeiro unchoke útil (peer que tem head/tail e nos unchoka)
 ├─ t8 primeiro bloco recebido
 ├─ t9 primeira peça verificada (hash) do head
 ├─ t10 head+tail presentes → demux probe consegue abrir (moov/cues/índice)
 ├─ t11 buffer inicial do player atingido (threshold de segundos/bytes)
 └─ t12 primeiro frame apresentado  ← TTFF percebido
```

Observações que mudam o diagnóstico:

- O qBittorrent normalmente **já passou de t3–t6** quando o usuário olha a
  velocidade: ele foi aberto antes, o torrent foi adicionado com `.torrent`
  ou magnet com trackers, a DHT já está bootstrapped e o resume já validou o
  que havia em disco. O Stremio, no fluxo típico, começa em t0 frio a cada
  play (engine criada sob demanda pelo streaming server, descoberta do zero).
- t10→t12 não é torrent: é player. Probe de demux lê head, pula para o tail
  (índice/`moov`), volta; depois o player exige um threshold de buffer antes
  do primeiro frame e pode transcodificar (HLS/ffmpeg) se o formato não for
  “web ready”. Um torrent rápido com transcode lento parece “torrent lento”.
- Peça é a unidade de verificação: com peças de 4–16 MiB (comuns em releases
  grandes), t9 exige baixar a peça inteira e conferir o hash antes de expor
  qualquer byte ao demux — mesmo que os primeiros 64 KiB tenham chegado em
  200 ms. TTFF mínimo ≈ tempo da maior peça crítica ÷ goodput útil nela.

## 2. Causas, uma a uma

### 2.1 Peer discovery: trackers, DHT, PEX, LSD

Quatro fontes com latências e coberturas muito diferentes:

| Fonte | Como funciona | Latência típica | Falha típica no fluxo Stremio |
|---|---|---|---|
| Trackers (UDP/HTTP) | announce → lista de peers | 1 RTT + DNS; rápido se o tracker responde | addon entrega poucos/nenhum `sources`; tracker morto/lento; tiers tentados em série |
| DHT (BEP 5/32) | lookup iterativo Kademlia `get_peers` | segundos se a tabela de roteamento está fria; sub-segundo quente | bootstrap frio a cada sessão; sem persistência de nós; UDP bloqueado/filtrado |
| PEX (BEP 11) | gossip `ut_pex` com peers já conectados | só depois da primeira conexão; deltas ~60 s | não ajuda no arranque; proibido em torrent privado (BEP 27) |
| LSD (BEP 14) | multicast na LAN | instantâneo, só LAN | irrelevante fora de casa; pode achar o próprio qBittorrent do usuário |

Pontos finos:

- No protocolo de addon do Stremio, o stream torrent é `infoHash` +
  `fileIdx` opcional + `sources` opcional (`tracker:<url>`, `dht:<hash>`).
  Se o addon entrega `sources` pobres (ou nenhum tracker, confiando em DHT),
  o Stremio descobre devagar mesmo num swarm saudável — enquanto o mesmo
  torrent no qBittorrent, adicionado via magnet completo ou `.torrent`, tem
  a lista de trackers do release. **Isto sozinho explica muitos casos
  “mesmo swarm”.**
- O soft limit do Stremio (§TL;DR) **desliga a descoberta** ao atingir
  ~21 Mbps com ≥5 peers: o conjunto de peers congela cedo, possivelmente com
  peers medíocres, e não há reposição quando eles chokam/caem. O qBittorrent
  continua descobrindo e fazendo *peer turnover* (descarta os piores, diala
  novos).
- Torrent privado (flag `private`): DHT/PEX/LSD proibidos por especificação;
  só tracker. Se o cliente de streaming não está na allowlist do tracker
  privado ou não manda passkey, ele recebe zero peers — enquanto o
  qBittorrent (cliente aprovado, passkey no announce) voa. Não é lentidão, é
  exclusão.
- IPv6: swarm moderno tem muitos peers só-v6 ou preferindo v6; cliente sem
  DHT v6 (BEP 32) / sem listen v6 enxerga um subconjunto menor e mais lento.

### 2.2 Conexões, handshake, µTP vs TCP, NAT

- **Teto de conexões**: 55 (Stremio default) vs 100/torrent (qBittorrent).
  Menos conexões ⇒ menos chances de unchoke rápido e menos diversidade de
  peças; em swarm fino (poucos seeds), cada slot conta.
- **Slots presos em handshake**: com `btHandshakeTimeout` de 20 s, peers
  mortos/NATados ocupam slots de conexão por muito tempo se a implementação
  não faz *connection racing* (diala muitos em paralelo, fica com os que
  respondem, cancela o resto). Em swarm público, fração grande dos endereços
  anunciados está morta ou inalcançável; quem diala em série ou com
  half-open baixo perde segundos preciosos de TTFF.
- **Alcançabilidade de entrada**: qBittorrent com porta forwarded/UPnP recebe
  conexões de entrada (inclusive de peers atrás de NAT que só conseguem
  dialar). O streaming server típico não tem porta aberta ⇒ só conexões de
  saída, subconjunto menor e enviesado do swarm.
- **µTP (BEP 29, LEDBAT)**: congestion control que cede para tráfego
  “foreground”. Em link com bufferbloat ou competindo com o próprio
  download TCP, µTP pode entregar bem menos que TCP; em compensação atravessa
  alguns NATs e não destrói a latência da casa. Cliente só-TCP perde peers
  µTP-only; cliente que prefere µTP sempre pode ficar lento em link
  congestionado. O libtorrent tem `mixed_mode_algorithm` para equilibrar
  TCP/µTP; engines simples não têm esse botão.
- **Reciprocidade/choke**: seeds e leechers unchokam quem mais faz upload
  para eles (tit-for-tat + optimistic unchoke). Um cliente de streaming que
  baixa só a janela do playhead, faz pouco upload e desconecta ao fechar o
  player é um cidadão pior do swarm que um qBittorrent seedando há horas.
  Em swarm sem seeds folgados, isso vira TTFF.

### 2.3 Piece picker: rarest-first vs sequencial vs deadline

Três estratégias, três objetivos:

- **Rarest-first** (default de download): maximiza saúde do swarm e
  throughput agregado; inútil para TTFF (a peça 0 pode ser a última).
- **Sequencial** (`sequential_download` no libtorrent; qBittorrent expõe
  como “Download in sequential order” + “first and last pieces first”):
  peças em ordem de índice. Simples e mantém filas cheias, mas, nas palavras
  da doc do libtorrent, é subótimo para streaming: a peça crítica pode estar
  pedida a um peer lento enquanto peers rápidos trabalham em peças futuras
  — *head-of-line blocking* por peer. Também prejudica o swarm se todos
  fazem (todos querem as mesmas peças, ninguém tem peças raras para trocar).
- **Time-critical/deadline** (`set_piece_deadline`): cada peça tem um prazo;
  a engine ordena peças por deadline e peers por *download queue time*
  estimado (bytes outstanding ÷ taxa estimada do peer), pede os blocos mais
  urgentes aos peers que entregam antes, ignora os 10% piores, e duplica
  pedidos (busy requests) quando uma peça passa do tempo médio de download
  + desvio. É o mecanismo desenhado para streaming; sequencial é o
  substituto pobre dele.

Corolários práticos:

- **Janela larga demais dilui banda** (zero-sum, doc do libtorrent): “any
  block you request that is not urgent takes away bandwidth from urgent
  pieces”. Pedir 32 peças de 4 MiB de uma vez (128 MiB em voo) com 20 Mbps
  úteis significa que a peça 0 compete com 127 MiB de futuro. TTFF pede
  janela crítica estreita e deadlines escalonados (peça *i* devida em
  `i × piece_time`), não “tudo devido agora”.
- **Head+tail primeiro, mas sem roubar o head**: demux precisa dos dois
  extremos; o tail deve ter deadline um pouco mais folgado que o head para
  não atrasar o primeiro frame quando o índice não é bloqueante (MKV com
  cues no fim vs MP4 com `moov` no fim têm urgências diferentes — quem sabe
  é o demux, não o picker genérico).
- **Duplicação/endgame**: sem re-pedir blocos de peças críticas a outro peer
  após timeout adaptativo, um único peer lento segura o frame. Com
  duplicação agressiva demais, banda vira redundância. O ponto certo é
  medido (§7), não chutado.
- **Bloco é 16 KiB**; pipelining por peer (`request_queue_time`,
  `max_out_request_queue`) decide se um peer rápido fica faminto esperando
  pedidos. Engine com fila rasa por peer não satura peer rápido de RTT alto.

### 2.4 Cache, disco e verificação

- Cache default de **2 GiB** no Stremio: filme maior que isso expulsa o
  começo enquanto baixa o fim; seek para trás re-baixa. “No caching” força
  re-download a cada seek/resume. Cache em disco lento (TV, HDD USB, cartão)
  vira gargalo de escrita/leitura e de hash.
- **Verificação na abertura**: engines baseadas em `torrent-stream` verificam
  peças já em disco (SHA-1 de tudo) antes do `ready`, salvo `verify: false`.
  Reabrir um título parcialmente cacheado pode custar segundos de hash antes
  de qualquer peer — invisível para o usuário, que só vê spinner.
- Fastresume: qBittorrent/libtorrent e rqbit têm resume que evita rehash;
  cliente sem resume paga o hash inteiro a cada abertura.
- Cache de peças em RAM vs disco: servir o player de RAM elimina seek de
  disco e cópias; mas RAM é o recurso escasso em TV. O desenho atual do
  telaneutra-source (LRU byte-capped, head/tail pinned, 64 MiB default) é o
  compromisso certo para desktop; TV pede cap menor e spill para disco.

### 2.5 Prefetch, streaming server e player

- O Stremio interpõe um **streaming server** (processo Node, porta 11470)
  entre engine e player: torrent → HTTP Range → player. Cada seek do player
  vira Range request; cada Range vira seleção de peças; timeouts de
  limpeza de engine/stream podem derrubar a sessão entre pausas. O hop em si
  (loopback) é barato; o custo é a *granularidade e o timing* dos pedidos do
  player: players pedem em rajadas, sondam head/tail, e só então leem
  sequencial. Se a engine só reage ao Range atual sem lookahead próprio, o
  buffer nunca cresce além do que o player pediu.
- **Threshold de buffer do player** domina o TTFF percebido em swarm bom:
  se o player exige X segundos antes de apresentar, TTFF ≥ tempo de baixar
  X segundos de mídia, mesmo com a peça 0 instantânea.
- **Transcode**: formato não suportado ⇒ ffmpeg no meio; TTFF vira tempo de
  probe + primeiro segmento HLS, e seek vira re-transcode. Comparar com
  qBittorrent+mpv local (decode direto) é injusto com o torrent.
- **Prefetch especulativo** é a alavanca que o Stremio não usa e o
  telaneutra pode: na tela de detalhe/hover, já resolver metadata e baixar
  head/tail dos 1–3 streams mais prováveis, com orçamento e cancelamento.
  TTFF percebido pode cair para ~tempo de demux+buffer se o clique confirma
  a previsão. Custo: banda/disco desperdiçados e exposição no swarm antes do
  play — precisa ser opt-in/orçado e nunca para torrent privado.

### 2.6 `fileIdx`, season packs e geometria

- Sem `fileIdx`, a regra do protocolo é **maior arquivo do torrent**. Em
  pack de temporada, isso pode ser outro episódio; com `fileIdx` errado do
  addon, o cliente baixa fielmente o arquivo errado e o player espera peças
  que não são as do vídeo (ou toca o episódio errado “rápido”).
- Peças são do torrent inteiro, não do arquivo: arquivo no meio do pack tem
  offset; as peças de fronteira contêm bytes do arquivo vizinho. Picker em
  coordenadas de arquivo precisa transladar (o `SparseReader` atual já faz:
  índices locais + `first_piece`/`shift` na borda da engine).
- Se a engine seleciona o torrent inteiro (todos os arquivos) em vez de só o
  arquivo tocado, banda vaza para outros episódios/extras. qBittorrent com
  arquivo único priorizado não tem esse vazamento; streaming server mal
  configurado tem.
- `fileMustInclude` (regex) e heurísticas de “maior vídeo” são fallback,
  não verdade: quando metadata chega e o `fileIdx` não bate com um arquivo
  de vídeo plausível, o certo é falhar rápido e tentar o próximo stream,
  não esperar o timeout do player.

### 2.7 Metadata (magnet/infoHash-only)

- Com só `infoHash`, não há lista de arquivos, tamanhos nem piece length até
  baixar a metadata via BEP 9 (`ut_metadata`, blocos de 16 KiB) de algum
  peer — que precisa ser descoberto e conectado antes. Metadata grande
  (pack com milhares de arquivos) = centenas de blocos; peer que rejeita
  (`reject`) ou some no meio reinicia o relógio.
- qBittorrent com `.torrent` pula essa fase inteira. Magnet com trackers
  bons resolve metadata em ~1 s; infoHash pelado com DHT fria pode levar
  dezenas de segundos — e o usuário atribui tudo a “download lento”.
- Cache de metadata por infoHash (persistente) elimina t5 em replays e em
  troca de stream do mesmo release. É barato e o Stremio não expõe isso
  como garantia.

### 2.8 Tabela-resumo: defaults que explicam a dor

Valores de Stremio: dumps de `server-settings.json` publicados (perfil
default, server 4.19–4.20.8; “fast” e “ultra_fast” de configs publicadas com
esses perfis — tratar como ordem de grandeza, não como spec atual fechada).
qBittorrent: defaults reportados e conferidos contra 5.2.4/5.3.1 por guias
recentes; confirmar na versão pinada do benchmark.

| Knob | Stremio Default | Stremio Fast* | Stremio Ultra Fast* | qBittorrent default |
|---|---|---|---|---|
| Max conexões | 55 | 200 | 400 | 500 global / 100 por torrent |
| Soft limit (para descoberta) | 2,5 MiB/s (~21 Mbps) | 4 MiB/s | 8 MiB/s | — (não para descoberta) |
| Hard limit de download | 3,5 MiB/s (~29 Mbps) | 37,5 MiB/s (~315 Mbps) | 75 MiB/s (~629 Mbps) | ilimitado |
| Min peers p/ estável | 5 | 10 | 10 | — |
| Handshake timeout | 20 s | 20 s | 25 s | libtorrent (adaptativo) |
| Request timeout | 4 s | 4 s | 6 s | libtorrent (adaptativo por peça) |
| Cache | 2 GiB | 2 GiB | 2 GiB | disco inteiro, fastresume |
| Picker | seleção por Range (torrent-stream) | idem | idem | rarest-first; sequencial opcional |
| Sessão | engine sob demanda | idem | idem | quente, DHT persistente |

\* Perfis Fast/Ultra Fast conforme configs publicadas; o ponto não é o número
exato, é que **o Default é um perfil de economia** (banda, conexões, RAM de
TV) sendo comparado com um cliente de download sem teto.

## 3. Por que o qBittorrent “ganha” mesmo sem sequencial

1. Ele mede outra coisa: velocidade instantânea agregada e % do torrent.
   Rarest-first satura o link com qualquer peça; o usuário vê MB/s altos
   mesmo sem nenhuma peça tocável em ordem.
2. Quando o usuário abre o arquivo parcial no player, já se passaram minutos
   de download quente; head/tail provavelmente já chegaram (com “first and
   last pieces first”, certamente).
3. Sessão quente + porta aberta + upload acumulado = unchokes melhores.
4. Sem teto de 29 Mbps, sem parada de descoberta, com 100 conexões/torrent.
5. libtorrent: picker, timeouts adaptativos, peer turnover, µTP+TCP,
   fastresume, cache de disco maduros há 15+ anos.

Conclusão: o alvo do telaneutra não é “bater o número de MB/s do
qBittorrent”, é **TTFF/seek/stall melhores que o Stremio no mesmo swarm e
não piores que um libtorrent bem dirigido por deadlines** — com o
qBittorrent sequencial como referência de sanidade, não como teto teórico.

## 4. Engines candidatas

### 4.1 libtorrent (C++, via FFI)

- A favor: `set_piece_deadline` time-critical completo (fila por peer,
  timeout adaptativo, busy requests), DHT/PEX/LSD/µTP/IPv6, v1+v2/híbrido,
  fastresume, file priorities, `sequential_download` se quiser, alerts para
  telemetria fina. É a engine do qBittorrent: benchmark contra ele isola
  *política* (deadlines) de *engine*.
- Contra: dependência C++ grande (binário, build multiplataforma, FFI
  unsafe na borda), settings_pack enorme e fácil de tunar errado, licença
  BSD (ok), e o risco de importar complexidade que o projeto evita. Rust
  bindings existentes variam em manutenção — avaliar pin/fork próprio fino.
- Papel no benchmark: **teto de referência** e candidata real.

### 4.2 rqbit / librqbit (Rust)

- A favor: Rust puro, streaming com seek por Range já existente, BEPs
  declarados incluem DHT (5/32), PEX (11), metadata (9), LSD (14), UDP
  tracker (15), privado (27), µTP (29), file selection em magnet (53);
  `SessionOptions` expõe DHT, trackers, listen, connect, `peer_limit`,
  fastresume, rate limits. Alinha com o comentário atual em
  `crates/telaneutra-source/src/torrent.rs` (“librqbit is the planned adapter”).
- Contra/limites a verificar na versão pinada: download **sequencial é o
  default e a única opção** declarada; não há API pública de deadline por
  peça comparável ao libtorrent — a priorização de streaming é interna
  (peças do stream são priorizadas) e a ordem entre arquivos é por
  prioridade de arquivo, não por zona/deadline do nosso picker. Ou seja:
  nosso picker puro (head/tail/critical/lookahead/background, duplicação
  crítica) **não é honrável** por um adapter fino sobre a API pública atual;
  ou aceitamos a política interna do rqbit, ou contribuímos/forkamos um
  hook de prioridades, ou o trait `TorrentEngine` muda de contrato.
  Também: só v1 (declarado em versões antigas; confirmar v2 na pinada),
  licença própria do repo (ler antes de redistribuir).
- Papel no benchmark: candidata real pela ergonomia Rust; precisa provar
  TTFF/seek sem deadlines expostos.

### 4.3 qBittorrent (referência, não candidata)

- libtorrent + UI + defaults de download. No benchmark entra headless
  (`qbittorrent-nox`, WebAPI) em dois modos: sequencial+first/last (o que o
  usuário faria) e rarest-first (controle de throughput). Se o telaneutra
  com deadlines não bater o qBittorrent sequencial em TTFF/seek no swarm
  controlado, a política está errada — não a engine.

### 4.4 Stremio streaming server (referência da dor)

- Se disponível no ambiente de teste, entra como referência “estado atual”
  nos perfis Default e Ultra Fast, via HTTP Range como o player real faz.
  Não é candidata; é a linha de base que o usuário sente. Internals atuais
  são fechados: tratar como caixa-preta medida, não como spec.

## 5. O que o telaneutra-source já tem (e o que falta na borda)

Já existe, em arquivos ainda não necessariamente ligados no `lib.rs`:

- `picker.rs`: picker puro e determinístico — zonas
  Head/Tail/Critical/Lookahead/Background, deadlines por bitrate
  (`now + (piece_start − playhead)/bitrate`), background rarest-first com
  disponibilidade zero por último, duplicação só crítica/velha/deadline
  perto, defaults: head/tail 2 peças, critical 10 s, lookahead 60 s,
  fallback 8/32 MiB, `max_inflight` 32, duplicar após 3 s, slack 5 s,
  máx. 2 cópias.
- `sparse.rs`: `SparseReader` sobre peças verificadas, bitmap+LRU
  byte-capped (64 MiB default), head/tail pinned, seek com geração +
  cancelamento, tradução arquivo→torrent na borda.
- `torrent.rs`: trait `TorrentEngine` — só peças verificadas expostas,
  deadlines consultivos, duplicação crítica, cancelamento best-effort.

Críticas que o benchmark deve confirmar/refutar:

1. `max_inflight: 32` peças é janela enorme com peças de 4–16 MiB
   (128–512 MiB em voo): dilui banda e atrasa a peça crítica (zero-sum).
   Inflight deveria derivar de `min(janela_critica_bytes, BDP estimado)`
   e do piece length, não ser constante.
2. Head/tail e peça no playhead com deadline `now` achata a urgência:
   deadlines escalonados por tempo-de-peça (`deadline_i = now + i·T_peça`)
   concentram banda na primeira peça e melhoram t9/t12.
3. Duplicar só após 3 s fixos é lento quando a peça média chega em 300 ms e
   agressivo quando chega em 10 s: timeout deve ser adaptativo
   (média + desvio do tempo de peça, como o libtorrent) com piso/teto.
4. Background rarest-first só deveria gastar banda com buffer saudável
   (ex.: buffered_ahead > lookahead/2 e goodput > 1,5× bitrate); senão é
   roubo de banda do playhead.
5. O trait não expõe: metadata assíncrona/cache, fontes de descoberta
   (trackers/DHT/peers conhecidos), seleção de arquivo/prioridades,
   estatísticas por peer/transporte, limites de conexão, nem eventos de
   estágio (t3–t9). Sem isso, nem telemetria de TTFF nem tuning são
   possíveis. Proposta de extensão do contrato está em §6.3 — desenho, não
   edição de crate.

## 6. Solução superior do telaneutra

Princípio: **remover estágios e esperas, não só acelerar o download.**

### 6.1 Sessão quente, descoberta paralela, prefetch orçado

- Uma sessão torrent por processo (não por play): DHT com tabela de
  roteamento persistida, cache de peers/trackers/metadata por infoHash,
  listen TCP+µTP com UPnP/NAT-PMP opt-in, IPv4+IPv6.
- Ao resolver streams de um título, registrar candidatos; na tela de
  detalhe (ou hover/foco prolongado), prefetch especulativo orçado dos
  top-N: metadata + head/tail apenas, com teto de banda/disco, cancelamento
  ao sair da tela, nunca em torrent privado, e respeito a rede medida.
  Isso move t3–t10 para antes do clique.
- Descoberta em paralelo total: todos os trackers de todos os tiers ao
  mesmo tempo (não em série), DHT `get_peers` imediato, LSD, peers em cache
  dialados na hora; PEX alimenta reposição. Parar descoberta por *buffer
  alvo atingido*, nunca por teto de velocidade estilo soft limit.
- Connection racing: dialar em leque (half-open generoso), handshake com
  timeout curto para *tentativa* (ex.: 5–8 s) mantendo tentativas em voo,
  ficar com os primeiros que completam extended handshake e têm peças
  úteis; peer turnover contínuo descartando choked/inúteis.

### 6.2 Picker por deadline, janela adaptativa, leitura in-process

- Manter o picker puro como política; engine (libtorrent) executa deadlines
  ou (rqbit) recebe prioridades equivalentes se o hook existir. Zonas e
  deadlines escalonados; janela crítica = `max(2 peças, bitrate × 5–10 s)`
  limitada em bytes; lookahead cresce só com folga de banda; background só
  com buffer cheio.
- Sem hop HTTP: demux lê do `RangeReader`/`SparseReader` in-process.
  Probe do demux vira pedidos head/tail explícitos com deadline, não Range
  requests que a engine precisa reinterpretar. Seek = nova geração +
  cancelamento imediato dos deadlines antigos (já desenhado).
- Só peças verificadas ao demux (contrato atual). *Partial-piece streaming*
  (entregar blocos antes do hash) cortaria t9, mas quebra o contrato de
  integridade e pode alimentar lixo ao decoder; só reconsiderar com prova
  de ganho grande no benchmark e isolamento do decoder — default: não.
- Cache: RAM LRU para janela quente + spill em disco com fastresume e
  metadata cache; cap por plataforma (desktop ≥ 512 MiB–2 GiB configurável,
  TV menor), head/tail pinned, eviction que nunca expulsa a janela do
  playhead. “No caching” não pode significar re-baixar a cada seek dentro
  da sessão.
- Upload cidadão: servir peças da janela/cache com slots razoáveis enquanto
  toca (reciprocidade melhora unchoke); parar ao fechar, sem seedar escondido.

### 6.3 Contrato de engine necessário (desenho)

Além do trait atual, o adapter precisa expor — de forma tipada e sem vazar
a engine para cima:

```text
add(info_hash, sources{trackers, dht_nodes, peers}, file_idx|file_must_include)
metadata() -> Pending | Ready{files, piece_len}   // com cache persistente
select_file(idx) / set_file_priorities(...)
request(pieces[{idx, deadline, duplicate}], generation) / cancel(generation)
availability() -> per-piece counts (background rarest-first)
stats() -> peers{connected, unchoked, by_source, by_transport},
           rates{down, up, redundant}, stage_timestamps{t3..t9}
set_limits(connections, half_open, upload_slots, rate_caps?)
events: MetadataReady, PeerConnected, FirstUnchoke, PieceVerified(idx)
```

Se a engine escolhida não honra `deadline`/`duplicate`, isso deve ser
explícito no tipo (capability), não um comentário — para o picker adaptar a
janela em vez de fingir controle que não tem.

### 6.4 Telemetria que o usuário vê

Overlay de diagnóstico (opt-in): estágio atual (“buscando peers via DHT”,
“metadata 62%”, “aguardando peça inicial — 14 peers, 3 unchoked”),
buffered-ahead em segundos, goodput vs bitrate, e a causa provável quando
trava (poucos peers / teto de perfil / metadata / transcode). Metade da dor
“Stremio lento” é spinner sem explicação; a outra metade é o teto de 29 Mbps.

## 7. Tuning: conexões e deadlines (valores para testar, não dogma)

Perfis propostos como pontos de partida do benchmark; o default final sai
dos dados, por plataforma.

| Knob | Desktop (ponto de partida) | TV / rede fraca | Por quê |
|---|---|---|---|
| Conexões/torrent | 100–200 | 55–100 | diversidade de unchoke sem esmagar roteador/CPU |
| Half-open / racing | 50–100 tentativas em voo | 25–50 | peers mortos não ocupam slot |
| Handshake timeout (tentativa) | 5–8 s | 8–12 s | RTT alto existe; slot preso não pode |
| Request timeout | adaptativo: média peça + ½ desvio, piso 2 s teto 15 s | idem | fixo de 4 s é curto p/ peça grande, longo p/ peça pequena |
| Upload slots | 4–8/torrent, rate-based se houver | 2–4 | reciprocidade sem saturar uplink |
| Rate cap download | nenhum; parar descoberta por buffer alvo | cap opcional do usuário | soft limit estilo Stremio é o anti-padrão |
| Janela crítica | bitrate×8 s, mín. 2 peças, máx. 64 MiB | bitrate×12 s | absorve jitter sem diluir |
| Lookahead | bitrate×60 s com folga de banda | bitrate×45 s | buffer cresce só se sobra banda |
| Deadlines | escalonados: `now + i·(piece_bytes/bitrate)`; tail = head + 1–2 s | idem | concentra na primeira peça |
| Duplicação | após timeout adaptativo, máx. 2–3 cópias, só crítica | máx. 2 | resgata head-of-line sem redundância grande |
| `max_inflight` | derivado: janela_crítica_bytes/piece_len + margem | idem | constante 32 dilui com peça grande |
| Background | só se buffered > lookahead/2 e goodput > 1,5×bitrate | desligado | saúde do swarm sem roubar playhead |

Interações a respeitar: conexões demais em Wi-Fi/roteador fraco pioram
perda e latência (µTP cede, TCP retransmite); deadline apertado demais em
todas as peças = nenhum deadline (a engine volta a sequencial); duplicação
+ janela larga = redundância que o benchmark deve medir em bytes, não em
sensação.

## 8. Benchmark reproduzível: libtorrent vs rqbit vs qBittorrent

Objetivo: decidir engine e tuning por TTFF/seek/stall em swarm controlado,
não por throughput de download completo.

### 8.1 Mídia de teste legal e determinística

Primária (gerada por nós, sem direito de terceiro):

- Vídeo sintético via ffmpeg (`testsrc2`/ruído para incompressível) em
  MKV e MP4, bitrates 5 / 20 / 50 Mbps, durações 10 min e 60 min;
  variantes `moov` no início vs fim, MKV com cues no fim.
- Pack multi-arquivo: 8 episódios sintéticos + extras + legendas, para
  testar `fileIdx` no meio do pack e vazamento para outros arquivos.
- Torrents criados pelo harness com piece length 256 KiB / 1 MiB / 4 MiB,
  flag privada on/off, announce só para o tracker local. Hashes e arquivos
  versionados por seed de geração; nada de swarm público na medição
  primária.

Secundária (realismo, ainda legal): Big Buck Bunny / Sintel (Blender,
CC BY 3.0; torrents públicos do WebTorrent) **seedados por nós** no swarm
controlado — mesmo conteúdo real, rede nossa. Swarm público só como
sanidade qualitativa separada, nunca como número de decisão (não é
reproduzível nem “mesmo swarm” entre execuções).

### 8.2 Swarm controlado

- Peers em containers/netns isolados, um processo por peer, papéis:
  seeds completos, leechers parciais com matriz de disponibilidade
  conhecida (ex.: head raro, tail só em 1 peer, buraco no meio), peers
  lentos/rápidos, peer que choka após X s, churn (entra/sai em tempos
  roteirizados).
- Rede moldada com `tc netem`/`tbf` por peer: taxa de upload por peer
  (0,5 / 2 / 10 Mbps), RTT (5 / 50 / 150 ms), perda (0 / 0,5 / 2 %),
  jitter. Loopback puro é proibido como cenário de decisão (rápido demais,
  esconde picker/timeout).
- Tracker local (UDP+HTTP) e DHT local/bootstrap controlado; cenários de
  descoberta separados dos de picker:
  - **Picker isolado**: lista de peers injetada (`x.pe`/add_peer), metadata
    conhecida (`.torrent`), descoberta desligada. Mede picker/deadline.
  - **Descoberta**: só tracker / só DHT fria / só DHT quente / fontes pobres
    estilo addon (sem tracker) / privado só-tracker.
  - **Metadata**: magnet sem metadata, metadata pequena vs pack grande.
- NAT: cenário com porta fechada (só saída) vs aberta, para quantificar o
  ganho de alcançabilidade em vez de atribuí-lo à engine.

### 8.3 Clientes sob teste (mesma carga, mesmo driver)

Um **driver de player virtual** único comanda todos: probe head→tail→head,
consumo sequencial à taxa do bitrate, threshold inicial (2 s de mídia),
seeks roteirizados (10 % / 50 % / 90 %, e volta), pausa/resume. Quem não
tem a peça quando o relógio virtual chega nela registra stall.

| Cliente | Como entra | Modos |
|---|---|---|
| libtorrent (harness externo ao repo, binário pinado) | deadlines do nosso picker via `set_piece_deadline` | deadline / sequencial / rarest (controle) |
| rqbit/librqbit (versão pinada) | stream Range da lib/HTTP, `only_files` = arquivo alvo | default / peer_limit variado |
| qBittorrent-nox (versão pinada) | WebAPI, arquivo priorizado, leitura do arquivo parcial | sequencial+first/last / rarest |
| Stremio server (se disponível) | HTTP Range como player real | Default / Ultra Fast (referência) |
| telaneutra (futuro) | `RangeReader` in-process | picker atual / picker tunado |

Justiça da comparação: mesmo `fileIdx` e só esse arquivo selecionado, cache
frio (diretórios novos) salvo cenário warm explícito, mesmo teto de upload,
mesma porta/NAT, mesmo conjunto inicial de peers, relógio monotônico do
harness. Onde a interface difere (HTTP Range vs leitura direta), medir os
dois modos e reportar o custo do hop separadamente — não esconder no TTFF.

### 8.4 Cenários (matriz mínima)

1. Swarm saudável: 20 seeds × 2 Mbps, RTT 50 ms, peça 1 MiB, 20 Mbps.
2. Swarm fino: 3 seeds × 1 Mbps + 10 leechers parciais (bitrate 5 Mbps).
3. Head raro/lento: peça 0 só num peer de 0,5 Mbps; resto rápido.
4. Peça grande: 4 MiB, bitrate 50 Mbps (4K), 50 peers.
5. Descoberta fria: magnet, sem tracker, DHT fria vs quente.
6. Metadata grande: pack 8 arquivos, magnet.
7. Seek: tocar 60 s, seek 50 %, tocar 60 s, seek 90 %, voltar a 10 %.
8. Stall/recovery: seeds somem por 20 s no meio; churn contínuo.
9. Cache quente: segundo play imediato; play após restart (fastresume).
10. Perfil limitado: teto 29 Mbps + 55 conexões (réplica do Default) em
    qualquer engine — prova o efeito do perfil isolado da engine.

### 8.5 Métricas (definições fechadas)

- **TTFF por estágio** t0–t12 (§1), com t12 = primeiro frame do player
  virtual (threshold atingido + demux pronto). Reportar p50/p95 e falhas
  (timeout 120 s = censurado, contado, nunca descartado).
- **Seek latency**: comando → primeiro byte do novo ponto; → frame
  (threshold de rebuffer); por alvo de seek.
- **Stalls**: contagem, duração total, maior stall, stalls/hora de mídia,
  buffered-ahead p5 durante reprodução.
- **Eficiência**: goodput útil, bytes redundantes (duplicação/cancelados),
  bytes de outros arquivos (vazamento `fileIdx`), upload total.
- **Descoberta**: tempo até 1/5/20 peers conectados e unchoked, por fonte
  (tracker/DHT/PEX/LSD/cache) e transporte (TCP/µTP).
- **Custo**: CPU média/pico, RSS, bytes escritos em disco, conexões
  tentadas/aceitas. Binário/tamanho da engine reportado à parte.
- Saída: JSONL por execução (config completa + seed + versões + timestamps
  por estágio) + resumo agregado gerado por script; gráfico só a partir do
  JSONL, nunca número digitado à mão.

### 8.6 Estatística e reprodutibilidade

- ≥30 repetições por célula principal (ou até IC bootstrap do p50 de TTFF
  < 10 % do valor), ordem randomizada/ABBA entre clientes para cancelar
  deriva da máquina, seeds pareadas entre clientes (mesmo roteiro de
  churn/netem).
- Versões pinadas (engine, qBittorrent, rqbit, ffmpeg, kernel/netem),
  configs em arquivo versionado, um comando reproduz a matriz e outro gera
  o relatório. Ambiente de referência descrito (CPU, RAM, disco, SO).
- Comparação por mediana/p95 com IC; “ganhou” exige IC sem sobreposição ou
  teste pareado — diferença de média com cauda enorme não decide.
- Ameaças à validade declaradas no relatório: mesmo host para seeds e
  cliente (CPU compartilhada), netem aproxima rede real, seeds que
  unchokam todos escondem reciprocidade (por isso cenário com choke
  tit-for-tat), mídia sintética tem keyframes/bitrate mais regulares que
  release real (por isso a mídia CC secundária).

### 8.7 Gates de aceitação propostos (para o telaneutra)

Contra o melhor entre libtorrent-deadline e qBittorrent-sequencial, no
swarm controlado:

- TTFF p50 ≤ melhor referência; p95 ≤ 1,25× melhor referência.
- Seek p95 ≤ 1,25× melhor referência; zero stall em cenário saudável após
  o start; stall total ≤ referência no cenário fino.
- Bytes redundantes ≤ 5 % do útil; vazamento para outros arquivos = 0.
- Sem teto de perfil: goodput sustentado ≥ 2× bitrate quando o swarm
  oferece, em qualquer perfil default.
- Se rqbit sem deadlines expostos ficar >25 % atrás no p95 de TTFF/seek
  nos cenários 3/4/7, a decisão é libtorrent (ou hook upstream no rqbit)
  — registrada com os JSONL, não por preferência de linguagem.

## 9. Diagnóstico rápido de um caso real “Stremio lento, qBittorrent rápido”

1. Perfil do Stremio é Default? Download colado em ~29 Mbps confirma o teto.
   Trocar para Ultra Fast e cache ≥10 GiB muda o quê?
2. Mesmo `infoHash` **e** mesmo `fileIdx`? O addon entregou `sources` com
   trackers, ou só infoHash? No qBittorrent foi magnet completo/`.torrent`?
3. Quantos peers conectados/unchoked em cada um no mesmo minuto? Porta do
   qBittorrent aberta e a do streaming server fechada?
4. O qBittorrent já tinha metadata/peças (resume) e o Stremio começou frio?
5. É transcode no Stremio (formato não web-ready) vs decode direto local?
6. Peça grande (≥4 MiB) + bitrate alto + poucos seeds: TTFF mínimo físico
   já é alto; nenhum cliente resolve, só prefetch/cache resolve.
7. Torrent privado: cliente de streaming aprovado no tracker?

## 10. O que não foi verificado

- Internals atuais do streaming server fechado do Stremio (picker exato,
  racing, verify on/off, timeouts de limpeza): inferidos de settings
  publicados, protocolo de addon e da linhagem enginefs/`torrent-stream`;
  medir como caixa-preta no benchmark.
- Valores exatos atuais dos perfis Fast/Ultra Fast e do Default em todas as
  plataformas (TV pode diferir): confirmar na versão alvo antes de citar
  como spec.
- API de prioridades/deadlines do librqbit na versão que seria pinada,
  suporte a v2 e termos de licença para redistribuição.
- Bindings Rust de libtorrent mantidos o bastante para pin/fork fino, e
  custo de binário/build por plataforma.

## Referências

- libtorrent, *Streaming implementation* (sequencial vs time-critical,
  download queue time, timeouts adaptativos, zero-sum):
  https://www.libtorrent.org/streaming.html
- libtorrent, `torrent_flags.hpp` (“Sequential mode is not ideal for
  streaming media. For that, see set_piece_deadline() instead”):
  https://www.libtorrent.org/include/libtorrent/torrent_flags.hpp
- Stremio (blog oficial), *Modify BitTorrent settings* (soft limit para
  descoberta; hard limit é o teto):
  https://blog.stremio.com/modify-bittorrent-settings/
- stremio-core, fixture de settings do streaming server (perfil default:
  55 conexões, soft 2621440, hard 3670016, min peers 5):
  https://stremio.github.io/stremio-core/src/stremio_core/types/streaming_server/response.rs.html
- Stremio Addon SDK, *Stream Object* (`infoHash`, `fileIdx` ausente =
  maior arquivo, `sources` tracker/DHT):
  https://stremio.github.io/stremio-addon-sdk/api/responses/stream.html
- rqbit (docs.rs, features/BEPs/streaming; sequencial como única opção):
  https://docs.rs/crate/rqbit/9.0.0-rc.0
- librqbit, `SessionOptions` (DHT, trackers, listen/connect, peer_limit,
  fastresume): https://docs.rs/librqbit/latest/librqbit/struct.SessionOptions.html
- qBittorrent defaults reportados/conferidos (500/100 conexões, DHT/PEX/LSD,
  TCP+µTP): https://www.androidhire.com/guide-to-qbittorrent-best-settings
- BEP index (5 DHT, 9 metadata, 11 PEX, 14 LSD, 27 privado, 29 µTP):
  https://bittorrent.org/beps/bep_0000.html
- Mídia legal de teste (Big Buck Bunny/Sintel, CC BY 3.0, torrents
  WebTorrent): https://wiki.pulsedmedia.com/wiki/Streaming_Your_First_Film_with_Jellyfin_on_a_Seedbox
