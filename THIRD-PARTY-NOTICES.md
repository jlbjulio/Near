Near is free software under the GNU General Public License, version 3 (see LICENSE).

Near's service uses the usbip-win2 USB/IP client drivers (Microsoft-signed; Near's setup runs usbip-win2's own unmodified installer): Copyright (c) 2021-2026 Vadym Hrynchyshyn, BSD 2-Clause License, https://github.com/vadimgrn/usbip-win2.

The full license texts are in the licenses folder next to this file.

Near uses Rust and these open-source libraries:

- windows, windows-core, windows-future, windows-collections, windows-numerics, windows-result, windows-strings, windows-link, windows-threading, windows-interface, windows-implement: Microsoft, MIT or Apache-2.0.
- serde, serde_core, serde_derive: David Tolnay and contributors, MIT or Apache-2.0.
- serde_json, itoa, memchr, zmij, proc-macro2, quote, syn, unicode-ident: their respective contributors, MIT or Apache-2.0 (see individual upstream license files).

## Native libraries and models shipped next to Near.exe

Each component belongs to its authors and is used under its own license. Near claims no ownership of them. Near loads every DLL below at run time from its own folder.

- **ONNX Runtime 1.31.0** (commit 402979ac1bef89dcd55add41eaa7277c407599eb), CPU execution provider, win-x64 release build, unmodified.
  Files: onnxruntime.dll. Copyright (c) Microsoft Corporation. License: MIT. Source: onnxruntime-win-x64-1.31.0.zip (SHA-256 3958D8A44984160692C1B4FFD0DE3CB48F8C39F9D34BB31E433DB06E30B82195). Third-party code compiled into onnxruntime.dll is listed in the ThirdPartyNotices.txt of that archive, whose terms apply.
- **webrtc-audio-processing 2.1** and **abseil-cpp 20240722.0**, statically linked, unmodified, with a small C wrapper (wapm_create / wapm_create_agc2 / wapm_process / wapm_destroy).
  Files: webrtc_apm.dll. Copyright (c) 2011, The WebRTC project authors; Copyright (c) 2011, Google Inc.; abseil-cpp: Copyright 2017-2024 The Abseil Authors, Copyright 2016-2017 Google Inc. License: webrtc-audio-processing BSD-3-Clause with Google's additional patent grant; abseil-cpp Apache License 2.0. Third-party code in the webrtc-audio-processing source tree, each under its own license: pffft (Julien Pommier; FFTPACK, UCAR), RNNoise (copy in webrtc\third_party\rnnoise), Ooura FFT (Takuya Ooura), fft (Mark Olesen), spl_sqrt_floor (Wilco Dijkstra, public domain). Source: https://freedesktop.org/software/pulseaudio/webrtc-audio-processing/webrtc-audio-processing-2.1.tar.xz (SHA-256 AE9302824B2038D394F10213CAB05312C564A038434269F11DBF68F511F9F9FE); abseil-cpp-20240722.0.tar.gz (SHA-256 F50E5AC311A81382DA7FA75B97310E4B9006474F9560AC46F54A9967F07D4AE3).
- **DeepFilterNet, libDF v0.5.6** (commit 978576aa8400552a4ce9730838c635aa30db5e61), C API, unmodified, with its pretrained DeepFilterNet3 model.
  Files: deepfilter.dll, DeepFilterNet3_onnx.tar.gz. Copyright (c) 2021 Hendrik Schröter. License: MIT OR Apache-2.0, used under MIT. deepfilter.dll statically links Rust crates under permissive licenses only (MIT / Apache-2.0 / BSD-0 / Zlib / Unlicense / CC0 / Unicode-DFS-2016; no copyleft), each under its own license. Source: https://github.com/Rikorose/DeepFilterNet/archive/978576aa8400552a4ce9730838c635aa30db5e61.tar.gz (SHA-256 61A0E88025B70643805ED1E0C29B9B07693B538BE538DD189972FC15C1212075).
- **RNNoise 0.2**, with its built-in model, unmodified.
  Files: rnnoise.dll. Copyright (c) 2007-2017, 2024 Jean-Marc Valin; Copyright (c) 2023 Amazon; Copyright (c) 2017, Mozilla; Copyright (c) 2005-2017, Xiph.Org Foundation; Copyright (c) 2003-2004, Mark Borgerding. License: BSD-3-Clause. Source: https://github.com/xiph/rnnoise/releases/download/v0.2/rnnoise-0.2.tar.gz (SHA-256 90FCE4B00B9FF24C08DBFE31B82FFD43BAE383D85C5535676D28B0A2B11C0D37).
- **liblc3 1.1.3** (commit 96a3af0beb5487aca3b98a4b992a539a1f6d80d1), unmodified, statically linked into near_native.dll.
  Copyright 2022 Google LLC. License: Apache License 2.0. Source: https://github.com/google/liblc3 (tag v1.1.3).
- **FFmpeg 7.1.5**, unmodified, LGPL build (no --enable-gpl, no --enable-nonfree; decoders aac and sbc, encoder sbc only).
  Files: avcodec-61.dll, avutil-59.dll, swresample-5.dll. Copyright (c) the FFmpeg developers (https://ffmpeg.org). License: GNU Lesser General Public License, version 2.1 or later. Source: https://ffmpeg.org/releases/ffmpeg-7.1.5.tar.xz (SHA-256 DE668509CAF9E35E3CD162473441FDB29538C6D96ED080292B3CF9E6FC5D558F). Relinking: Near loads these DLLs dynamically. You may replace them with your own build of FFmpeg, and you may modify and reverse-engineer Near as far as needed to do so and to debug such changes.
- **DPDFNet** (Ceva), Hugging Face Ceva-IP/DPDFNet revision dd6818d00f50c836fed43a6243ebe49116de5964, unmodified.
  Files: models\dpdfnet2_48khz_hr.onnx, models\dpdfnet8_48khz_hr.onnx. Copyright Ceva. License: Apache License 2.0.
- **FastEnhancer** (aask1357), releases onnx-48khz-v1 and onnx-vd-v1.0.0, unmodified.
  Files: models\fastenhancer48k_t.onnx, models\fastenhancer48k_b.onnx, models\fastenhancer48k_s.onnx, models\fastenhancer48k_m.onnx, models\fastenhancer48k_l.onnx, models\fevd_gtcrn_spec.onnx (GTCRN architecture trained by the FastEnhancer authors). Copyright (c) 2025 AHN Sung Hwan. License: MIT. Source: https://github.com/aask1357/fastenhancer.
- **GTCRN** (Xiaobin Rong), commit 502ebfab64da7c4a9af78dcb9c6ceef1ebb01c73, unmodified.
  Files: models\gtcrn_simple.onnx. Copyright (c) 2024 Rong Xiaobin. License: MIT. Source: https://github.com/Xiaobin-Rong/gtcrn.
- **NSNet2** (Microsoft DNS-Challenge), commit 5582dcf5ba43155621de72a035eb54a7d233af14.
  Files: models\nsnet2_48k.onnx. Credit: NSNet2 baseline model nsnet2-20ms-48k-baseline.onnx by Microsoft Corporation, from https://github.com/microsoft/DNS-Challenge. Copyright (c) Microsoft Corporation. License: model weights Creative Commons Attribution 4.0 International (CC BY 4.0, https://creativecommons.org/licenses/by/4.0/); code MIT. Modified: yes, the model graph was changed so the GRU states are graph inputs and outputs; the weights are unchanged.

Windows APIs and Windows system libraries are supplied by the operating system.
AirPods and Apple are trademarks of Apple Inc. Near is an independent project and is not affiliated with Apple.
