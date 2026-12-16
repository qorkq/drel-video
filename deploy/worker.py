"""Offline Russian captions and voice-over. Run in a private, per-job directory."""

import html
import os
from pathlib import Path
import re
import subprocess
import sys
import wave

for name in ("OMP_NUM_THREADS", "OPENBLAS_NUM_THREADS", "MKL_NUM_THREADS"):
    os.environ[name] = "1"
os.environ["HF_HUB_OFFLINE"] = "1"

ROOT = Path(__file__).resolve().parent
SRT = Path("captions.srt")
CYRILLIC = re.compile("[а-яё]", re.I)
MAX_MS = 600_000
RATE = 16000
TIMING = re.compile(r"(\d{1,2}:\d\d:\d\d[.,]\d{3})\s+-->\s+(\d{1,2}:\d\d:\d\d[.,]\d{3})")


def timestamp(ms):
    return f"{ms // 3600000:02}:{ms // 60000 % 60:02}:{ms // 1000 % 60:02},{ms % 1000:03}"


def millis(value):
    h, m, s, ms = map(int, re.split("[:,.]", value))
    return ((h * 60 + m) * 60 + s) * 1000 + ms


def clean(text):
    text = re.sub(r"<[^>]{0,200}>|\{\\[^}]{0,128}\}", " ", html.unescape(text))
    return " ".join(text.replace("\x00", "").split())


def existing(duration, path=SRT, *, english=False):
    """Remove repeated rolling WebVTT lines before feeding sentences to TTS."""
    if not path.exists() or path.stat().st_size > 8 * 1024 * 1024:
        return []
    cues = []
    previous = []
    for block in re.split(r"\n[ \t]*\n", path.read_text("utf-8-sig", errors="replace")):
        lines = block.strip().splitlines()
        if lines and lines[0].strip().isdigit():
            lines.pop(0)
        if not lines or not (match := TIMING.match(lines[0].strip())):
            continue
        start, end = map(millis, match.groups())
        end = min(end, duration)
        if start >= end:
            continue
        words = clean(" ".join(lines[1:])).split()
        if len(words) > 160 or len(cues) >= 3000:
            return []
        overlap = 0
        if cues and start <= cues[-1][1] + 250:
            for n in range(min(len(previous), len(words), 64), 0, -1):
                if previous[-n:] == words[:n] and (n > 1 or words == previous):
                    overlap = n
                    break
        previous = words
        text = " ".join(words[overlap:])
        if text:
            cues.append((start, end, text))
        elif cues:
            a, b, text = cues[-1]
            cues[-1] = (a, max(b, end), text)
    if not any((re.search("[a-zA-Z]", s) if english else CYRILLIC.search(s)) for _, _, s in cues):
        return []
    if sum(len(text) for _, _, text in cues) > 24_000:
        return []
    return sorted(cues)


def audio_samples():
    import numpy as np

    # Only the local, normalized MP4 is passed to FFmpeg.
    result = subprocess.run(
        ["ffmpeg", "-nostdin", "-v", "error", "-protocol_whitelist", "file",
         "-f", "mov", "-i", "input.mp4", "-map", "0:a:0", "-vn", "-t", "601",
         "-ac", "1", "-ar", str(RATE), "-f", "s16le", "pipe:1"],
        stdin=subprocess.DEVNULL, capture_output=True, timeout=90,
    )
    if result.returncode or not result.stdout:
        raise SystemExit(3)
    samples = np.frombuffer(result.stdout, dtype="<i2")
    if len(samples) > (MAX_MS + 100) * RATE // 1000:
        raise SystemExit(4)
    return samples.astype(np.float32) / 32768


def recognize(samples, known_ru, have_captions, english):
    from faster_whisper import WhisperModel

    model = WhisperModel(str(ROOT / "whisper"), device="cpu", compute_type="int8",
                         cpu_threads=1, num_workers=1, local_files_only=True)
    # Segment iteration is lazy. Reuse language detection without first decoding
    # an English translation of already-Russian speech.
    def decode(ru):
        return model.transcribe(
            samples, task="transcribe" if ru else "translate", language="ru" if ru else None,
            vad_filter=True, vad_parameters={"min_silence_duration_ms": 450},
            beam_size=2, best_of=1, temperature=0, condition_on_previous_text=False,
        )

    segments, info = decode(known_ru)
    russian = known_ru or (info.language == "ru" and info.language_probability >= 0.65)
    if have_captions:
        return russian and info.duration_after_vad > 0, []
    if english and not russian:
        return False, phrases(english)
    if not info.duration_after_vad:
        raise SystemExit(3)
    if russian and not known_ru:
        segments, info = decode(True)
    cues = []
    for part in segments:
        text = clean(part.text)
        if not text or part.end <= part.start or part.no_speech_prob > 0.85:
            continue
        cues.append((round(part.start * 1000), round(part.end * 1000), text))
    if not cues:
        raise SystemExit(3)
    return russian, cues


def translate(cues):
    import ctranslate2
    from sentencepiece import SentencePieceProcessor

    root = ROOT / "ru-model" / "translate-en_ru-1_9"
    sp = SentencePieceProcessor(model_file=str(root / "sentencepiece.model"))
    translator = ctranslate2.Translator(str(root / "model"), device="cpu",
                                        compute_type="int8", intra_threads=1, inter_threads=1)
    output = []
    for i in range(0, len(cues), 8):
        batch = cues[i:i + 8]
        inputs = [sp.encode(s, out_type=str) for _, _, s in batch]
        results = translator.translate_batch(inputs, beam_size=3, max_decoding_length=256,
                                              no_repeat_ngram_size=4)
        for (start, end, _), result in zip(batch, results):
            text = clean(sp.decode(result.hypotheses[0]))
            if text:
                output.append((start, end, text))
    return output


def readable(cues):
    """Split long sentences into short captions with proportional timing."""
    import textwrap

    for start, end, text in cues:
        parts = textwrap.wrap(text, width=66, break_long_words=False, break_on_hyphens=False)
        if len(parts) < 2 or end - start < 900 * len(parts):
            yield start, end, text
            continue
        total = sum(map(len, parts))
        cursor, count = start, 0
        for line in parts:
            count += len(line)
            stop = start + (end - start) * count // total
            yield cursor, stop, line
            cursor = stop


def phrases(cues):
    """Group short neighbouring cues and discard non-speech sound labels."""
    result = []
    for start, end, text in cues:
        text = re.sub(r"\[[^]]{0,80}\]|[♪♫\[\]<>]", "", text).strip()
        if not re.search(r"\w", text):
            continue
        if len(text) > 500:
            raise SystemExit(5)
        if result:
            a, b, prev = result[-1]
            if start <= b + 220 and end - a <= 8500 and len(prev) + len(text) < 145:
                result[-1] = (a, max(end, b), prev + " " + text)
                continue
        result.append((start, end, text))
    return result


def fit(pcm, rate, frames):
    """Compress time, preserving pitch, only where the voice would overlap."""
    if len(pcm) <= frames * 2:
        return pcm
    speed = len(pcm) / (frames * 2)
    if speed > 3.5:
        raise SystemExit(5)
    factors = []
    while speed > 2:
        factors.append("atempo=2")
        speed /= 2
    factors.append(f"atempo={speed:.5f}")
    data = subprocess.run(
        ["ffmpeg", "-nostdin", "-v", "error", "-f", "s16le", "-ac", "1",
         "-ar", str(rate), "-i", "pipe:0", "-af", ",".join(factors), "-f", "s16le", "pipe:1"],
        input=pcm, capture_output=True, check=True, timeout=15,
    ).stdout
    return data[:frames * 2]


def speak(cues, duration):
    from piper_tts import PiperVoice, SynthesisConfig

    lines = phrases(cues)
    if not lines or not any(CYRILLIC.search(text) for _, _, text in lines):
        raise SystemExit(3)
    if sum(len(s) for _, _, s in lines) > 24000:
        raise SystemExit(5)
    voice = PiperVoice.load(ROOT / "voice" / "ru_RU-denis-medium.onnx")
    rate = voice.config.sample_rate
    track = bytearray((duration * rate // 1000) * 2)
    rendered = 0
    for i, (start, end, text) in enumerate(lines):
        following = lines[i + 1][0] if i + 1 < len(lines) else duration
        stop = min(duration, following, end + 650)
        frames = (stop - start) * rate // 1000
        if frames < rate // 10:
            continue
        config = SynthesisConfig(length_scale=0.92, noise_scale=0.5, noise_w_scale=0.333)
        pcm = b"".join(chunk.audio_int16_bytes for chunk in voice.synthesize(text, syn_config=config))
        pcm = fit(pcm, rate, frames)
        offset = (start * rate // 1000) * 2
        track[offset:offset + len(pcm)] = pcm
        rendered += len(pcm)
    if not rendered or not any(track):
        raise SystemExit(5)
    with wave.open("voice.wav", "wb") as out:
        out.setparams((1, 2, rate, 0, "NONE", "not compressed"))
        out.writeframes(track)


def main(mode):
    if mode not in ("dub", "subs", "ru-subs"):
        raise SystemExit(2)
    samples = audio_samples()
    duration = len(samples) * 1000 // RATE
    captions = existing(duration)
    english = existing(duration, Path("english.srt"), english=True) if not captions else []
    original_ru, transcript = recognize(samples, mode == "ru-subs", bool(captions), english)
    del samples
    if not captions:
        if not transcript:
            raise SystemExit(3)
        captions = transcript if original_ru else translate(transcript)
        if not any(CYRILLIC.search(s) for _, _, s in captions):
            raise SystemExit(5)
        SRT.write_text("".join(
            f"{n}\n{timestamp(a)} --> {timestamp(min(b, duration))}\n{s}\n\n"
            for n, (a, b, s) in enumerate(readable(captions), 1) if min(b, duration) > a
        ), encoding="utf-8")
    if mode == "dub":
        if original_ru:
            Path("original.ru").touch()
        else:
            speak(captions, duration)


if __name__ == "__main__":
    try:
        main(sys.argv[1])
    except Exception as exc:
        # Never put source media, a transcript or credentials in service logs.
        print(f"Speech processing failed ({type(exc).__name__})", file=sys.stderr)
        raise SystemExit(5) from None
