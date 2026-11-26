import unittest
from types import SimpleNamespace

from trailing_exit import BAR, HORIZON, SECOND, coverage, trailing_exit


class TrailingExitTests(unittest.TestCase):
    def setUp(self):
        self.entry_time = 4 * BAR
        self.entry_index = self.entry_time // SECOND
        self.times = list(range(0, self.entry_time + HORIZON + SECOND, SECOND))

    def test_exit_only_after_strict_close_against_previously_frozen_level(self):
        # The first candle touches and recovers to exactly the level. Only the
        # second candle closes through it; its own extreme must not enter its trail.
        for long, adverse in [(True, 99), (False, 101)]:
            with self.subTest(long=long):
                prices = [100] * len(self.times)
                first_boundary = (self.entry_time + BAR) // SECOND
                second_boundary = (self.entry_time + 2 * BAR) // SECOND
                prices[first_boundary - 3] = adverse
                prices[second_boundary - 1] = adverse
                position = SimpleNamespace(start=self.entry_index, long=long, exits=prices)
                exit_index, all_fresh = trailing_exit(self.times, position, len(self.times) - 1)
                self.assertEqual(exit_index, second_boundary)
                self.assertTrue(all_fresh)

    def test_gap_after_possible_exit_excludes_the_whole_comparison(self):
        gap_start = self.entry_time + 6 * BAR
        times = [t for t in self.times if not gap_start < t < gap_start + 11 * SECOND]
        self.assertEqual(coverage(times, [gap_start + 11 * SECOND], self.entry_index),
                         ("gap_over_10s", None))

    def test_later_stale_boundary_excludes_only_the_strict_sensitivity(self):
        early = self.entry_time + BAR
        late = self.entry_time + 2 * BAR
        times = [t for t in self.times if t not in (late - SECOND, late - 2 * SECOND)]
        prices = [99 if t == early - SECOND else 100 for t in times]
        position = SimpleNamespace(start=self.entry_index, long=True, exits=prices)
        status, cap = coverage(times, [], position.start)
        self.assertEqual(status, "paired")
        exit_index, all_fresh = trailing_exit(times, position, cap)
        self.assertEqual(times[exit_index], early)
        self.assertFalse(all_fresh)


if __name__ == "__main__":
    unittest.main()
