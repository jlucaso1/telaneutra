# TTFF benchmark: resultados (rqbit vs libtorrent vs sequencial)

Execução de 2026-12-26 sobre `docs/ttff-benchmark.md`. Harness em
`crates/telaneutra-torrent/examples/ttff_bench.rs`; o braço
libtorrent roda um binário externo pré-compilado (`--lt-bin`, mesmo
contrato JSON) — nenhum fonte C++ vive neste repo, que é 100% Rust.
Números reais de swarm local legal; nada de swarm público.
Limitações declaradas no fim — ler antes de decidir.

## TL;DR / decisão fundamentada

- **Não trocar de engine com base nestes dados.** No cenário com
  banda moldada (o que diferencia), o adapter rqbit atual teve o
  melhor TTFF p50 (3,67 s) contra sequencial puro (5,47 s),
  libtorrent-deadline como configurado (7,70 s) e
  libtorrent-sequencial (22,39 s — tail só no fim do download).
- O libtorrent ganhou em throughput bruto loopback (540–560 Mbps
  p50 vs 262 do adapter, 370 do sequencial; build debug do lado
  Rust, ver limitações) e em seek moldado (6,10/5,80 s vs
  8,39/6,15 s do adapter). Isso não compensa, hoje, +4,73 MB de
  `.so` C++ (`libtorrent-rasterbar.so.2.0.10` = 4.733.552 B),
  FFI/build multiplataforma e uma segunda engine para manter.
- O problema mensurável do adapter não é TTFF, é **diluição**:
  ele pega head+tail rápido (demux p50 0,90 s moldado) mas os
  chunks seguintes disputam banda com tail/lookahead/background
  sequencial — stall simulado p50 3,73 s e seek50+2 s de 8,39 s
  (o download sequencial de base continua do início; o seek
  espera a fronteira sequencial chegar perto do alvo).
  Prioridade de correção: janela/anchors do adapter e
  cancelamento real no seek, não troca de engine.
- O braço libtorrent-deadline **não prova** que libtorrent é pior
  para streaming em geral: prova que `set_piece_deadline` sozinho,
  aplicado após a metadata contra seeders com upload capado, não
  preemptou a fila de pedidos de fundo nesta configuração
  (peça 0 só aos ~3,8 s p50, com ~3,5 MB já baixados — debug
  `TTFF_LT_DEBUG=1`). Tuning de `request_queue_time`/
  `max_out_request_queue`/prioridades é experimento futuro
  antes de qualquer decisão definitiva de engine.

## Custo de dependência / binário (pedido explícito)

- **Zero dependências novas.** O harness é um `[[example]]` de
  `telaneutra-torrent` com `required-features = ["librqbit"]`, reusando
  só o que a crate já tinha opcional: `librqbit 9.1`
  (`default-features = false`, feature `rust-tls`) e `tokio`.
  `Cargo.toml` do workspace e das outras crates intocados;
  `telaneutra-ui` nem depende de `telaneutra-torrent` ainda.
- App (`telaneutra`, release, Forge): **4.859.896 B** com o
  harness presente na árvore — ele não entra no binário do app
  (example só compila sob demanda) e
  `forge test -p telaneutra-torrent --no-default-features` passa sem
  compilar o harness nem a stack de rede.
- Harness Rust debug: 100.933.848 B em disco (debuginfo;
  `.text` 25.759.998 B). Cliente libtorrent: 50.864 B +
  `.so` de 4.733.552 B linkado dinamicamente. Nenhum dos dois é
  distribuído com o app.
- Compilação: Forge. Primeira build debug do example neste
  worktree: 8m58s sob contenção forte da VM (load >10, outras
  frentes; 196 units do store, 877,6 s de rustc pulados).
  Incremental do example: ~5–27 s. `telaneutra-ui --release`: 1m42s
  (39 units do store). g++ do cliente libtorrent: ~6–32 s.

## Método

- Mídia sintética legal gerada pelo harness: ffmpeg 9.1,
  `testsrc2` 1280x720@30 + ruído, x264 ultrafast, MKV 40 s,
  25.411.676 B (5,08 Mbps reais), piece length 256 KiB
  (97 peças), info-hash
  `6844becd7c4e3dc0314e285f59e9d898708af81c`.
- Swarm: 2 seeders librqbit locais (mesmo arquivo, hardlink),
  tracker HTTP local do próprio harness (BEP 3, compact peers,
  intervalo 5 s). **Tracker UDP/DHT impossíveis nesta VM:**
  `sendto` UDP retorna EPERM (verificado com python e com o
  silêncio total do tracker UDP); TCP loopback funciona.
  DHT/LSD/UPnP/uTP desligados nos seeders, no cliente sequencial
  e no libtorrent (TCP only). O adapter rqbit roda **como está**
  (defaults da `RqbitSession`: DHT/LSD ligados, mas UDP bloqueado
  os neutraliza; descoberta efetiva foi o tracker HTTP do magnet).
- Cenários: `loopback` (upload dos seeders sem teto, n=5/braço) e
  `shaped-7.5mbps` (cada seeder capado a 468.750 B/s de upload
  via `LimitsConfig`, total 7,5 Mbps = 1,5× o bitrate da mídia,
  n=8/braço). Ordem dos braços rotacionada por repetição.
  Cliente frio a cada run (diretório novo), seeders quentes.
- Braços, mesma carga de player virtual:
  1. `rqbit` — adapter atual (`RqbitSession` + `SparseReader` +
     picker, zonas viram anchor streams).
  2. `seq` — baseline sequencial: librqbit direto, um stream,
     leituras sequenciais, sem picker/anchors (o probe head/tail
     é do player, igual para todos).
  3. `lt-deadline` — libtorrent-rasterbar 2.0.10, sequencial
     desligado, `set_piece_deadline` escalonado na janela
     (peça i devida em i×tempo-de-peça a 5 Mbps), tail devida em
     500 ms, deadlines refeitos a cada seek.
  4. `lt-seq` — libtorrent `sequential_download` + prioridade
     máxima nas peças first/last após a metadata.
- Player virtual: metadata (magnet, BEP 9) → probe head 256 KiB
  → probe tail 64 KiB → 8 chunks de 1 s de mídia lidos o mais
  rápido que a engine entrega (timestamps de chegada) → seek
  50% (+4 chunks) → seek 90% (+3 chunks).
  - `metadata` = add até metadata+seleção (adapter) / metadata
    pronta (demais).
  - `head` = primeira peça do head verificada e legível.
  - `demux` = head+tail presentes e EBML+Cluster no head
    (proxy de demuxável; não é decode real).
  - `TTFF` = max(demux, chegada do 2º chunk) = 2 s de mídia
    bufferizados e demux pronto.
  - `seek+2s` = comando de seek até 2 chunks do novo ponto.
  - `stall` = simulação offline a 1× a partir das chegadas
    (start com 2 chunks; chunk atrasado = stall até chegar,
    relógio desliza). Não é reprodução em tempo real.
  - `throughput` = bytes verificados do arquivo ÷ tempo total
    do run (inclui background; no moldado satura no teto).
- Ambiente: Linux x86_64 (kernel 7.0.0-58), 4 vCPU visíveis
  (cota compartilhada ~1,5 CPU), 8 GiB RAM, Forge v0.2.4,
  nightly-2026-11-13, g++ 13.3. Harness Rust em **debug**
  (deps release frias + contenção); libtorrent é o `.so`
  otimizado da distro. Loopback throughput do lado Rust está
  subestimado por isso; o cenário moldado é limitado por rede,
  não por CPU.
- libtorrent não estava instalado e **não foi instalado no
  sistema**: `apt-get download` (sem sudo) de
  `libtorrent-rasterbar-dev`/`libtorrent-rasterbar2.0t64`
  2.0.10-1.1build2 + `libboost1.83-dev` + `libssl-dev`,
  extraídos com `dpkg-deb -x` num prefixo local; o cliente
  libtorrent foi compilado contra esse prefixo com rpath, fora
  deste repo. Sem `--lt-bin`, os braços `lt-*` são pulados e
  declarados, nunca simulados.

## Números (p50 / p95)

### Loopback sem teto (n=5 por braço)

| braço | metadata | head | demux | TTFF | seek50+2s | seek90+2s | stall | throughput |
|---|---|---|---|---|---|---|---|---|
| rqbit | 86/190 ms | 164/299 ms | 218/391 ms | 297/395 ms | 169/217 ms | 110/116 ms | 0/0 ms | 262/403 Mbps |
| seq | 61/169 ms | 118/286 ms | 180/405 ms | 197/475 ms | 116/201 ms | 115/221 ms | 0/0 ms | 370/463 Mbps |
| lt-deadline | 85/100 ms | 120/365 ms | 302/416 ms | 368/426 ms | 5/52 ms | 4/65 ms | 0/0 ms | 540/1023 Mbps |
| lt-seq | 93/187 ms | 155/232 ms | 199/504 ms | 289/584 ms | 2/98 ms | 1/10 ms | 0/0 ms | 560/811 Mbps |

Loopback é piso de latência, não decisão: todo mundo baixa o
arquivo quase inteiro antes do seek (seek ≈ 0 no libtorrent).

### Moldado 7,5 Mbps total, mídia 5,08 Mbps (n=8 por braço)

| braço | metadata | head | demux | TTFF | seek50+2s | seek90+2s | stall | throughput |
|---|---|---|---|---|---|---|---|---|
| rqbit | 198/568 ms | 392/903 ms | 904/3928 ms | **3674/4180 ms** | 8391/8407 ms | 6150/6701 ms | 3725/5387 ms | 7,4/7,6 Mbps |
| seq | 171/295 ms | 399/573 ms | 5465/6082 ms | 5469/6084 ms | 7824/8392 ms | 6736/6793 ms | **0/0 ms** | 7,6/7,6 Mbps |
| lt-deadline | 109/372 ms | 3792/5336 ms | 5790/7402 ms | 7701/9269 ms | **6101/7810 ms** | **5801/6800 ms** | 603/2902 ms | 7,0/7,3 Mbps |
| lt-seq | 205/400 ms | 300/26983 ms | 19564/26983 ms | 22386/26990 ms | 6/2202 ms | 4/9 ms | 0/12589 ms | 7,5/7,6 Mbps |

Leitura:

- Adapter vence TTFF moldado porque os anchors trazem o tail
  cedo (demux p50 0,90 s vs 5,46 s do sequencial, que só pega o
  tail quando a fronteira sequencial chega lá). Mas paga depois:
  stall p50 3,73 s (começa cedo e a janela dilui a banda de
  1,5×) e os piores seeks. O sequencial começa tarde e nunca
  trava nesta carga — TTFF e stall são o mesmo orçamento.
- `lt-seq`: prioridade first/last aplicada após a metadata não
  resgatou o tail (demux p50 19,56 s; num run até o head só veio
  aos 26,98 s). Sequencial puro é incompatível com probe
  head/tail, como o doc de desenho previa.
- `lt-deadline`: seeks moldados melhores, TTFF/head piores pelo
  burst de fundo pré-política (acima). Throughput um pouco
  abaixo do teto (7,0 vs 7,5 Mbps) sugere redundância de
  deadline/duplicação ou ramp mais lento — não medido em bytes
  redundantes nesta rodada.

## Achados colaterais (verificados no harness)

1. **librqbit anuncia porta 4240** ao tracker se
   `ListenerOptions.announce_port` não for setado, mesmo com
   `listen_addr` fixo (fallback em `session.rs`). Seeders do
   harness só ficaram alcançáveis depois de setar
   `announce_port`. O adapter atual não seta listen/announce:
   em swarm real ele anuncia uma porta onde não escuta —
   alcançabilidade de entrada comprometida. Corrigir no adapter.
2. **UDP bloqueado nesta VM** (EPERM em `sendto`): tracker UDP,
   DHT, LSD e µTP não são testáveis aqui. Qualquer número de
   descoberta DHT/PEX/µTP precisa de outro ambiente.
3. Libtorrent pausado não busca metadata (verificado): aplicar
   política antes do download exige outro caminho
   (prioridades via `add_torrent_params` com contagem de peças
   conhecida, ou aceitar o burst inicial).
4. `dont_download` no fundo do libtorrent quebra o seek: os
   peers desconectam quando a janela completa e não voltam
   (peers=0 por 30 s+ no debug). Fundo precisa ficar baixável
   ou o seek precisa de `force_reannounce`.
5. Ao sair, o processo do adapter imprime panic de shutdown do
   tokio (`A Tokio 1.x context was found, but it is being
   shutdown`) depois de entregar o resultado — drop do runtime
   do adapter merece olhar, fora do escopo deste bench.
6. `Cargo.lock` da main está defasado (`telaneutra-player` ausente);
   qualquer build o reescreve. Não incluído neste trabalho.

## Limitações / o que não foi provado

- 2 seeders no mesmo host, sem RTT/perda/churn/choke, sem NAT,
  sem peers parciais ou head raro: picker sob diversidade real
  de swarm não foi medido. Matriz completa em
  `docs/ttff-benchmark.md` §8.4 (netem, peça 1/4 MiB, pack
  multi-arquivo, descoberta fria) continua pendente.
- Player virtual sem decode: demux é proxy EBML/Cluster, stall é
  simulação offline, leitura adiantada o mais rápido possível
  muda a janela em relação a um player real a 1×.
- Build debug do lado Rust vs `.so` otimizado do libtorrent;
  contenção de CPU da VM (outras frentes) infla caudas —
  p95 aqui é ordem de grandeza, não gate.
- Um único tamanho de peça (256 KiB), um bitrate, um arquivo.
  Peça de 4 MiB muda o TTFF mínimo físico e pode inverter
  conclusões de janela.
- libtorrent só foi testado numa configuração de deadline;
  tuning sério dele (fila de pedidos, prioridades desde o add,
  `suggest_mode`) pode mudar o braço. Decisão de engine
  definitiva exige essa rodada + swarm com RTT.

## Rebench pós-diluição + zero-copy lease (2026-12-26)

Depois das correções de diluição (background gated até a janela de
deadline estar have; adapter stream-only `only_files = []` com no
máximo dois anchors — crítico mais cedo + tail — e um stream
keepalive estacionado no EOF para o torrent não parecer finished e
desconectar seeders) e do lease zero-copy (fence-gated release,
`FramePool::adopt`, reuso de buffer). Mesmo harness, build debug,
mídia regenerada nos mesmos parâmetros (25,4 MB, peça 256 KiB;
info-hash difere da rodada anterior). VM sob contenção maior que a
rodada original (load 9–23, outras frentes): caudas são ordem de
grandeza. Braços libtorrent não rerodados; `seq` rerodado como
controle na primeira leva.

### Moldado 7,5 Mbps — rqbit antes → depois (n=8)

| métrica | antes p50/p95 | depois p50/p95 |
|---|---|---|
| metadata | 198/568 ms | 373/578 ms |
| head | 392/903 ms | 761/1178 ms |
| demux | 904/3928 ms | 1560/2897 ms |
| TTFF | 3674/4180 ms | **2659/3726 ms** |
| seek50+2s | 8391/8407 ms | 11181/15525 ms |
| seek90+2s | 6150/6701 ms | 7280/10143 ms |
| stall | 3725/5387 ms | **685/4496 ms** |
| throughput | 7,4/7,6 Mbps | 7,5/7,6 Mbps |

Controle `seq` na mesma leva (n=8, primeira rodada): TTFF p50
~5,06 s, seek50+2s ~7,87 s, seek90+2s ~7,20 s, stall 0 — igual à
rodada original, então o cenário não mudou; metadata/head do
adapter piores são contenção de CPU do build debug, não rede
(throughput segue no teto).

Leitura honesta:

- **TTFF −28% e stall p50 −82%**: a diluição que roubava banda da
  janela crítica caiu; o adapter começa antes e trava muito menos.
- **Seek piorou** (seek50 p50 +33%): a fila de pedidos já emitida
  aos peers antes do seek drena na taxa moldada (468.750 B/s por
  seeder) antes das peças do novo ponto, e a API pública do
  librqbit não cancela pedidos em voo nem expõe deadline por peça.
  O adapter baixa o arquivo quase inteiro até o fim do run
  (progresso p50 = arquivo completo) porque a janela de lookahead
  (60 s) cobre um arquivo de 40 s e cada anchor enfileira 32 MiB.
  Próximo passo é cancelamento real no seek / janela menor, não
  mais anchors.
- **1 timeout em 13 runs shaped**: na primeira leva, o rep 5 do
  rqbit abortou (`piece 56 did not arrive in time`, peça da região
  do seek50) sob load ~20; a segunda leva (n=8) completou sem
  timeout. Não reproduzido, não explicado — registrar como
  resíduo, não como verde.

Loopback (n=3, só sanidade): rqbit TTFF p50 718 ms, stall 0,
throughput p50 ~89 Mbps (debug, contenção) vs 262 Mbps da rodada
original — piso de latência sem valor de decisão, como antes.

### Lease zero-copy (micro-bench)

`crates/telaneutra-video/examples/lease_bench.rs`, release, NV12
1920×1080 (3.110.400 B/frame), 600 frames, std only, zero deps
novas. Contadores do pool são a prova; wall-clock nesta VM
contended variou ±50% entre rodadas, valores abaixo são faixas de
3 rodadas:

| caminho | ns/frame | bytes copiados | alocações do pool |
|---|---|---|---|
| acquire + cópia (antigo) | 1,29–2,18 ms | 3.110.400 | 1 (reuso 599) |
| adopt (zero-copy atual) | 2,00–2,20 ms | **0** | **0** (adopted 600) |
| acquire in-place (decoder escreve no pool) | 0,34–0,95 ms | 0 | 1 (reuso 599) |

Adopt elimina a cópia de frame inteiro (`frame_bytes_copied = 0`
no player, assertado em teste) mas **não ganha em wall-clock**
neste micro-bench: o buffer adotado não volta ao decoder, então
com a free list cheia cada release dropa 3,1 MB e o frame seguinte
aloca de novo — o churn de alocação/drop domina o ciclo de vida do
lease. O caminho in-place (decoder escrevendo direto no buffer
reciclado do pool) é o mais rápido e é o próximo passo para o
ganho aparecer; hoje o decoder ainda entrega `Vec<u8>` por frame.

## Reproduzir

```sh
# libtorrent local sem sudo (prefixo extraído, nada no sistema)
mkdir -p /tmp/lt && cd /tmp/lt
apt-get download libtorrent-rasterbar-dev libtorrent-rasterbar2.0t64 \
  libboost-system-dev libboost1.83-dev libssl-dev
for d in *.deb; do dpkg-deb -x "$d" root; done

# harness libtorrent: fonte C++ externo a este repo (não versionado
# aqui). Compile fora do repo contra o prefixo e passe só o binário:
#   g++ -O2 -std=c++17 -fexceptions -I/tmp/lt/root/usr/include \
#     -DTORRENT_LINKING_SHARED -DBOOST_ASIO_ENABLE_CANCELIO \
#     -DBOOST_ASIO_NO_DEPRECATED -DTORRENT_USE_OPENSSL \
#     -DTORRENT_USE_LIBCRYPTO -DTORRENT_SSL_PEERS -DOPENSSL_NO_SSL2 \
#     /caminho/externo/ttff_libtorrent.cpp -o /tmp/ttff_libtorrent \
#     -L/tmp/lt/root/usr/lib/x86_64-linux-gnu \
#     -ltorrent-rasterbar -lssl -lcrypto \
#     -Wl,-rpath,/tmp/lt/root/usr/lib/x86_64-linux-gnu
# Contrato do binário: --mode deadline|seq --magnet M --work DIR
# --duration-secs S; última linha do stdout é o JSON do run, mesmo
# contrato dos braços Rust.

export PATH="$HOME/.forge/bin:$HOME/.cargo/bin:$PATH"
export FORGE_ALLOW_UNTRUSTED_BACKEND=1
forge build -p telaneutra-torrent --example ttff_bench
./target/debug/examples/ttff_bench bench --out /tmp/telaneutra-ttff \
  --reps-loopback 5 --reps-shaped 8 --lt-bin /tmp/ttff_libtorrent
# saída: tabela p50/p95 + /tmp/telaneutra-ttff/results.jsonl (1 linha/run)
```

Sem `--lt-bin`, roda só `rqbit`/`seq` e declara os braços
libtorrent pulados.
