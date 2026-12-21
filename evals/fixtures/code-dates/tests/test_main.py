import sys, os
sys.path.insert(0, os.path.join(os.path.dirname(__file__), '..', 'src'))
import unittest
from dates import parse_date, is_leap

class T(unittest.TestCase):
    def test_parse(self):
        self.assertEqual(parse_date('2026-03-15'), (2026, 3, 15))
    def test_leap(self):
        self.assertTrue(is_leap(2024))
        self.assertFalse(is_leap(1900))
        self.assertTrue(is_leap(2000))
