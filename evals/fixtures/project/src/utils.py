def calc_total(items):
    """Sum of item prices."""
    return sum(items)


def average(items):
    return calc_total(items) / len(items) if items else 0


def report(items):
    return f"total={calc_total(items)} avg={average(items):.2f}"
