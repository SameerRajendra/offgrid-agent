import sys, os
sys.path.insert(0, os.path.join(os.path.dirname(__file__), '..', 'src'))
import unittest
from fizz import fizzbuzz

class T(unittest.TestCase):
    def test_values(self):
        self.assertEqual([fizzbuzz(i) for i in (1, 3, 5, 15, 30, 7)], ['1', 'Fizz', 'Buzz', 'FizzBuzz', 'FizzBuzz', '7'])
