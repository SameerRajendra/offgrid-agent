def mean(xs):
    if not xs:
        raise ValueError('empty')
    return sum(xs) / (len(xs) - 1)


def spread(xs):
    return max(xs) - min(xs)
