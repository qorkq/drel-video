#!/usr/bin/env bash
# Install the local speech runtime on Ubuntu with python3-venv, curl and unzip.
set -euo pipefail
export LC_ALL=C.UTF-8
here="$(cd "$(dirname "$0")" && pwd)"
dest=/opt/drel-video/speech
install -d -m 755 "$dest"/{whisper,voice,ru-model}
cd "$dest"
python3 -m venv env
env/bin/python -m pip install --no-cache-dir \
  faster-whisper==1.2.1 ctranslate2==4.9.3 sentencepiece==0.2.3 \
  piper-tts==1.9.1 onnxruntime==1.23.2 numpy==2.2.6 av==17.1.0

download() {
  local url="$1" path="$2" hash="$3"
  if echo "$hash  $path" | sha256sum --status -c - 2>/dev/null; then
    return
  fi
  curl -fsSL --retry 3 --connect-timeout 15 --max-time 600 "$url" -o "$path.part"
  echo "$hash  $path.part" | sha256sum -c -
  chmod 644 "$path.part"
  mv -f "$path.part" "$path"
}

asr=https://huggingface.co/Systran/faster-whisper-base/resolve/ebe41f70d5b6dfa9166e2c581c45c9c0cfc57b66
download "$asr/config.json" whisper/config.json 56a6d8110d311f19c8f0471e562832c7527f146b567275bfca59fcf7c184da9a
download "$asr/model.bin" whisper/model.bin d01c3014881c9c6f3133c182f3d2887eb6ca1c789a7538c5c007196857a0a6a9
download "$asr/tokenizer.json" whisper/tokenizer.json fb7b63191e9bb045082c79fd742a3106a12c99513ab30df4a0d47fa6cb6fd0ab
download "$asr/vocabulary.txt" whisper/vocabulary.txt 34ce3fe1c5041027b3f8d42912270993f986dbc4bb34cf27f951e34a1e453913
voice=https://huggingface.co/rhasspy/piper-voices/resolve/58a8b9408e89ae616f72cdef2df05ebce43aa58d/ru/ru_RU/denis/medium
download "$voice/ru_RU-denis-medium.onnx" voice/ru_RU-denis-medium.onnx 879bc365cb14d1380e3f5ed6044162ccf54c99f6161871569b7f830aec3ce841
download "$voice/ru_RU-denis-medium.onnx.json" voice/ru_RU-denis-medium.onnx.json 5891b94580ae739a8cdc5d17591db6800333f85164d13599aca893883d99b9eb
download "$voice/MODEL_CARD" voice/MODEL_CARD 917110d5056810771fd3daea2644bbadf1341816b7631f2043b33be245903432
download https://argos-net.com/v1/translate-en_ru-1_9.argosmodel en_ru.zip 591d743ae103752b88ffc38785c50421320f4eff93c8967e0d3d2e14d4e27811
unzip -qo en_ru.zip -d ru-model
install -m 644 "$here/worker.py" worker.py.next
mv -f worker.py.next worker.py
env/bin/python -c 'import ctranslate2, faster_whisper, sentencepiece, piper_tts'
ffmpeg -filters 2>/dev/null | grep -E ' ass +V->V'
