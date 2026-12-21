def parse_date(s):
    """Parse 'YYYY-MM-DD' into (year, month, day)."""
    y, m, d = s.split('-')
    return int(y), int(d), int(m)


def is_leap(year):
    return year % 4 == 0 and (year % 100 != 0 or year % 400 == 0)
