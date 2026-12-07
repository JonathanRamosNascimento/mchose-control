# Protocolo do receptor MCHOSE (C-Media `291d:385d`)

Documento da engenharia reversa feita para o **MCHOSE Control**. Vale para os headsets
que usam o mesmo receptor 2.4 GHz: **V9 PRO, V9, G9 PRO e S9 PRO** (o modelo é
identificado pela string de produto USB, ex.: `MCHOSE V9 PRO`).

## Fontes

| Fonte | O que forneceu |
|---|---|
| Descritores USB / HID do dispositivo (`lsusb -v`, `/sys/class/hidraw/*/device/report_descriptor`) | Interfaces, endpoints e os *report IDs* existentes |
| **M HUB Web** (`www.mchose.com.cn`, app Vue/Vite com WebHID) | Implementação JavaScript do perfil `BLK`: bytes de comando, parsing das respostas, regras de firmware |
| **MCHOSE Online OTA Tool** (`cdn.mchose.com.cn/OTA/PC/prod/`) | Catálogo e protocolo de atualização de firmware (idêntico ao do M HUB Web) |
| **MCHOSE HUB** para Windows (`MCHOSE_HUB_installer.zip` → NSIS → `app-64.7z` → Electron) | Pacote de driver `libs/S9_PRO_14429`: driver de áudio `BLK2025GHS.sys` + APO Xear `CmApoIce.dll` |

Nada foi executado do software oficial: os pacotes foram apenas extraídos e lidos.

## Topologia USB

```
291d:385d  "C-Media Electronics Inc" / "MCHOSE V9 PRO"   USB 2.0 full speed
├── if 0  HID      EP 0x82 IN (int, 64 B)  · EP 0x03 OUT (int, 64 B)   ← protocolo vendor
├── if 1  Audio Control (UAC1)   Feature Unit 9 (mute+volume L/R) · Feature Unit 5 (mic)
├── if 2  Audio Streaming OUT    2 ch · 24 bit · 48 kHz
└── if 3  Audio Streaming IN     1 ch · 24/16 bit · 48 kHz
```

No Windows o driver proprietário só se associa a `USB\VID_291D&PID_385D&MI_01` (áudio).
O HID continua com o driver genérico do sistema — por isso o mesmo protocolo funciona
pelo `hidraw` no Linux.

## Headset no cabo USB (`0d8c:0343`)

Com o cabo, o headset entra em modo “placa de som” e aparece como **outro** dispositivo,
`0d8c:0343` (VID genérico da C-Media) / `MCHOSE V9 PRO HEADSET`, com as mesmas interfaces
do receptor e os mesmos reports `0x55`, `0xAA` e `0x41` (falta só o `0xED`). O receptor
continua plugado, mas fica sem o headset. Medido em um V9 PRO com headset `1015` e
receptor `0013`:

| Consulta | Headset no cabo | Receptor, enquanto isso |
|---|---|---|
| Bateria `55 65 01` | `55 65 <nível> 00`: **status sempre 0** | sem resposta |
| Bateria espontânea | `55 65 <nível> 03` (carregando), a cada ~10 s | — |
| Modo `55 11` | **sem resposta** | sem resposta |
| Firmware `AA 01 <alvo>` | sempre a versão do headset, qualquer que seja o alvo | responde a própria; a do headset falha (`EPIPE`) |

Não foi testado se o comando de *definir* o modo tem efeito pelo cabo.

## Report IDs (interface 0)

| ID | Usage page | Tipo | Payload | Uso |
|---|---|---|---|---|
| `0x55` | `0xFF90` | Input + Output | 63 B | **Comandos, respostas e notificações** |
| `0xAA` | `0xFF22` | Feature | 63 B | **Versão de firmware** |
| `0x41` | `0xFF82` | Input + Output | 63 B | Dados de atualização de firmware (OTA) |
| `0xED` | `0xFF21` | In/Out 1 B · Feature 15 B | — | Canal C-Media padrão (não usado pelo HUB) |
| `0x06` | Consumer | Input | 2 B | Vol+/Vol−/Mute/Play… (tratado pelo kernel) |
| `0x07` | Telephony | Input + LEDs | — | Hook/mute de telefonia (tratado pelo kernel) |

Os frames abaixo são escritos como no `hidraw`: **byte 0 = report ID**, seguido do payload,
completado com zeros até 64 bytes (o Chrome faz o mesmo preenchimento no Windows).

## Comandos (report `0x55`)

### Modo de som

| Ação | Frame enviado | Resposta (input `0x55`) |
|---|---|---|
| Ler | `55 11 00 …` | `55 11 <modo> …` |
| Definir | `55 21 01 <modo> 00 …` | (nenhuma; o app relê com `55 11`) |

`<modo>`: `00` = Game 1 · `01` = Game 2 · `02` = Music. O headset também envia `55 11 <modo>`
espontaneamente quando o botão de modo do fone é pressionado.

### Bateria

| Ação | Frame enviado | Resposta |
|---|---|---|
| Ler | `55 65 01 00 …` | `55 65 <nível> <status> …` |

* `<nível>`: porcentagem 0–100.
* `<status>`: `02` descarregando · `03` carregando · `04` carga completa · `1A` **headset desligado/em repouso** (receptor conectado).

Leituras de bateria também chegam sem solicitação.

## Firmware (feature report `0xAA`)

1. `SET_FEATURE`: `AA 01 <alvo> 00 …` — `<alvo>`: `00` headset · `01` receptor
2. aguardar **300 ms**
3. `GET_FEATURE` do report `0xAA` → `AA 01 b0 b1 b2 b3 …`

A versão é a concatenação **decimal** dos 4 bytes: `00 00 02 09` → `"0029"` → 29.

### Regra "P1 / P8"

O HUB só usa **bateria e modo de som** quando o firmware do receptor é novo o bastante
(perfil "P8"): V9 PRO ≥ **8**, G9 PRO ≥ **6**. Receptores mais antigos ("P1") respondem
apenas à consulta de firmware. Versões de referência no HUB: V9 PRO → receptor `0008`,
headset `0029`.

## Atualização de firmware (OTA)

Implementada em `crates/mchose-core/src/firmware.rs` a partir do código da ferramenta
online. A ferramenta e o HUB só a fazem **pelo receptor** (`291d:385d`), tanto para o
receptor quanto para o headset. O headset no cabo também declara o report `0x41`, mas
nenhum software oficial o usa, então o MCHOSE Control também não.

### Transferência

1. Enviar `55 55 <alvo> 00 …`. **Atenção:** aqui `<alvo>` é `00` receptor · `01` headset, o
   contrário da consulta de versão.
2. Esperar `55 02 01 00` (pronto) por até 5 s.
3. Enviar o arquivo inteiro em frames `41 <63 bytes>`; o último é completado com zeros.
4. Durante o envio: `55 60 FF` = pausar, `55 60 00` = continuar.
5. Resultado, em até 20 s: `55 01 01 00` = sucesso · `55 01 00 00` = falha.

Depois, o receptor reinicia sozinho (~30 s); o headset precisa ser ligado pelo botão.
Versões mínimas: V9 PRO receptor 8 / headset 29 · G9 PRO receptor 6 / headset 25.

### Catálogo

`https://cdn.mchose.com.cn/OTA/PC/prod/otaFile/otaConfig_prod.json`, com chaves como
`MCHOSE V9 PRO PID14429`. Os arquivos ficam em `otaFile/<dir>/<headset|dongle>/<fileName>`.
O headset tem duas linhas, separadas pelo primeiro dígito da versão: `0xxx` (China) e
`1xxx` (internacional). Em 07/12/2026, para o V9 PRO: receptor `0013`, headset `0036` e
`1015`. (O `otaConfigApp_prod.json`, usado pelo HUB, não lista o V9 PRO.)

### Formato do arquivo (`AOTA`)

Little-endian, CRC-32 do zlib:

| Offset | Campo |
|---|---|
| `0x00` | `"AOTA"` |
| `0x04` | CRC do cabeçalho, de `0x08` até o fim dele |
| `0x0A` / `0x0C` | tamanho do cabeçalho (`0x400`) / número de arquivos |
| `0x10` / `0x12` | offset do diretório (`0x200`) / dos dados (`0x400`) |
| `0x14` / `0x18` | tamanho total do arquivo / CRC dos dados |
| diretório | entradas de 32 B: nome (12 B), `+0x10` offset, `+0x14` tamanho, `+0x1C` CRC |

O `ota.xml` interno identifica a imagem: `cmedia_model` e `cmedia_guid` (modelo),
`cmedia_tx` (`y` receptor · `n` headset) e `version_code` (`0x01000105` = `1015`).
`cargo run --example check_firmware -- arquivo.bin` confere e mostra esses dados.

## Sequência de inicialização usada pelo HUB

1. Ler firmware do receptor.
2. Se P8: ler bateria; se o headset **não** estiver em repouso, ler firmware do headset.
3. Ler modo de som.
4. Escutar notificações em `0x55` (bateria e modo).

## EQ, surround, microfone: onde ficam?

Nenhum desses recursos passa pelo HID. No HUB eles são chamados via
`desktop.invoke("AudioSDKCall", …)` (`setEQ_Slider`, `setXearSurroundEnable`,
`setEnable_VIRTUALBASS_LFX`, `setEnable_MAGICVOICE`, `setAINREnable`…), que vai para o SDK
nativo do **Xear** da C-Media. O pacote de driver traz o `CmApoIce.dll`, registrado como
*Audio Processing Object* de reprodução (SFX/MFX/EFX) e gravação no motor de áudio do
Windows — strings como `XearONE`, `VirtualBassApp.cpp`, `AudioBrilliantApp.cpp`,
`Xear Surround Headphone` confirmam. Ou seja: **todo o processamento é feito no PC**.

No Linux o MCHOSE Control faz o mesmo papel com o PipeWire:

| Xear (Windows) | MCHOSE Control (Linux) |
|---|---|
| EQ 10 bandas (`eq_band_N_gain_db`) | `bq_peaking` × 10 por canal (31 Hz…16 kHz, Q 1,41, ±12 dB) |
| Virtual Bass | `bq_lowshelf` (nível + frequência de corte) |
| Audio Brilliant | `bq_highshelf` |
| Surround Headphone | Crossfeed (passa-baixa 700 Hz + atraso 0,3 ms entre canais) |
| AINR / Voice Clarity / Mic leveling | `module-echo-cancel` com WebRTC (supressão de ruído, AGC, passa-alta, transientes) |

## Escopo de segurança

O MCHOSE Control **nunca** escreve no report `0xED`. No `0x41` só escreve durante uma
atualização de firmware pedida e confirmada pelo usuário, com um arquivo já validado. Fora
disso, só são usados os comandos de leitura e o de modo de som, exatamente como no app
oficial.
