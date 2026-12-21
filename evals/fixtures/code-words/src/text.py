def reverse_words(s):
    """'hello big world' -> 'world big hello'"""
    return ' '.join(s.split(' ')[::1])


def count_words(s):
    return len(s.split())
