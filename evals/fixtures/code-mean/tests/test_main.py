import sys, os
sys.path.insert(0, os.path.join(os.path.dirname(__file__), '..', 'src'))
import unittest
from stats import mean, spread

class T(unittest.TestCase):
    def test_mean(self):
        self.assertEqual(mean([2, 4, 6]), 4)
        self.assertEqual(mean([5]), 5)
    def test_spread(self):
        self.assertEqual(spread([3, 9, 1]), 8)
    def test_empty(self):
        with self.assertRaises(ValueError):
            mean([])
