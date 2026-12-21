import sys, os
sys.path.insert(0, os.path.join(os.path.dirname(__file__), '..', 'src'))
import unittest
from pricing import final_price

class T(unittest.TestCase):
    def test_member(self):
        self.assertEqual(final_price(100, True), 90)
        self.assertEqual(final_price(19.99, True), 17.99)
    def test_guest(self):
        self.assertEqual(final_price(100, False), 100)
