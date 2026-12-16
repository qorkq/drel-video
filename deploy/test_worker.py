"""Fast checks for timing and control flow. Does not load speech models."""
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch
import os

import worker as w


class SpeechTests(unittest.TestCase):
    def setUp(self):
        before = os.getcwd()
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.addCleanup(os.chdir, before)
        os.chdir(folder.name)

    def test_srt_languages_and_rollup(self):
        w.SRT.write_text("1\n00:00:00,000 --> 00:00:01,100\n<i>Добрый день</i>\n\n"
                         "2\n00:00:01,000 --> 00:00:03,000\nДобрый день\nКак дела?\n", "utf-8")
        self.assertEqual(w.existing(2800), [(0, 1100, "Добрый день"), (1000, 2800, "Как дела?")])
        w.SRT.write_text("00:00:00,100 --> 00:00:01,200\nHello", "utf-8")
        self.assertFalse(w.existing(1300))
        self.assertEqual(w.existing(1300, english=True), [(100, 1200, "Hello")])

    def test_one_timeline(self):
        for ms in (0, 103, 23_421, 599_999):
            self.assertEqual(w.millis(w.timestamp(ms)), ms)
        parts = list(w.readable([(500, 9300, "Короткая фраза. " * 11)]))
        self.assertGreater(len(parts), 1)
        self.assertEqual((parts[0][0], parts[-1][1]), (500, 9300))
        self.assertTrue(all(left[1] == right[0] for left, right in zip(parts, parts[1:])))
        self.assertEqual(w.phrases([(0, 500, "[музыка]"), (500, 1300, "Добрый"),
                                    (1300, 2200, "вечер!")]), [(500, 2200, "Добрый вечер!")])

    def test_preserve_russian_original(self):
        with patch.object(w, "audio_samples", return_value=range(16_000)), \
                patch.object(w, "recognize", return_value=(True, [(0, 1000, "Привет")])), \
                patch.object(w, "speak") as synth, patch.object(w, "translate") as mt:
            w.main("dub")
            self.assertTrue(Path("original.ru").is_file())
            self.assertIn("Привет", w.SRT.read_text("utf-8"))
            synth.assert_not_called()
            mt.assert_not_called()

    def test_subtitles_do_not_change_audio(self):
        with patch.object(w, "audio_samples", return_value=range(16_000)), \
                patch.object(w, "recognize", return_value=(False, [(0, 1000, "Hello")])), \
                patch.object(w, "translate", return_value=[(0, 1000, "Привет")]), \
                patch.object(w, "speak") as synth:
            w.main("subs")
            self.assertIn("Привет", w.SRT.read_text("utf-8"))
            synth.assert_not_called()
            self.assertFalse(Path("voice.wav").exists())

    def test_do_not_silently_return_an_untranslated_clip(self):
        with patch.object(w, "audio_samples", return_value=range(16_000)), \
                patch.object(w, "recognize", return_value=(False, [])):
            with self.assertRaises(SystemExit) as exc:
                w.main("subs")
            self.assertEqual(exc.exception.code, 3)
            self.assertFalse(w.SRT.exists())


if __name__ == "__main__":
    unittest.main()
