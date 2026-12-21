import sys, os
sys.path.insert(0, os.path.join(os.path.dirname(__file__), '..', 'src'))
import unittest
from text import reverse_words, count_words

class T(unittest.TestCase):
    def test_reverse(self):
        self.assertEqual(reverse_words('hello big world'), 'world big hello')
        self.assertEqual(reverse_words('one'), 'one')
    def test_count(self):
        self.assertEqual(count_words('a b  c'), 3)
