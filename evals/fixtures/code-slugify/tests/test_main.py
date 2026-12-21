import sys, os
sys.path.insert(0, os.path.join(os.path.dirname(__file__), '..', 'src'))
import unittest
from slug import slugify

class T(unittest.TestCase):
    def test_basic(self):
        self.assertEqual(slugify('Hello, World!'), 'hello-world')
    def test_spaces(self):
        self.assertEqual(slugify('  Many   spaces here '), 'many-spaces-here')
    def test_digits(self):
        self.assertEqual(slugify('Top 10 Tips'), 'top-10-tips')
