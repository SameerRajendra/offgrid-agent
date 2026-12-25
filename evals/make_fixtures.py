"""Builds evals/fixtures/ deterministically. Run: python -I evals/make_fixtures.py

Fixtures are committed; rerun this only to change them. Office files are
written with the standard library (zipfile), so no extra packages are needed.
"""
import random
import shutil
import sys
import zipfile
from pathlib import Path

ROOT = Path(sys.argv[0]).resolve().parent / "fixtures"


def w(base, rel, text):
    p = ROOT / base / rel
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text(text, encoding="utf-8", newline="\n")


def docx(base, rel, paragraphs):
    p = ROOT / base / rel
    p.parent.mkdir(parents=True, exist_ok=True)
    body = "".join(f"<w:p><w:r><w:t xml:space=\"preserve\">{t}</w:t></w:r></w:p>" for t in paragraphs)
    with zipfile.ZipFile(p, "w", zipfile.ZIP_DEFLATED) as z:
        z.writestr("[Content_Types].xml", '<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>')
        z.writestr("_rels/.rels", '<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>')
        z.writestr("word/document.xml", f'<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>{body}</w:body></w:document>')


def xlsx(base, rel, rows):
    p = ROOT / base / rel
    p.parent.mkdir(parents=True, exist_ok=True)

    def cell(ref, v):
        if isinstance(v, (int, float)):
            return f'<c r="{ref}"><v>{v}</v></c>'
        return f'<c r="{ref}" t="inlineStr"><is><t>{v}</t></is></c>'

    xml_rows = []
    for i, row in enumerate(rows, 1):
        cells = "".join(cell(f"{chr(65 + j)}{i}", v) for j, v in enumerate(row))
        xml_rows.append(f'<row r="{i}">{cells}</row>')
    sheet = f'<?xml version="1.0" encoding="UTF-8"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>{"".join(xml_rows)}</sheetData></worksheet>'
    with zipfile.ZipFile(p, "w", zipfile.ZIP_DEFLATED) as z:
        z.writestr("[Content_Types].xml", '<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/></Types>')
        z.writestr("_rels/.rels", '<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>')
        z.writestr("xl/workbook.xml", '<?xml version="1.0" encoding="UTF-8"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Stock" sheetId="1" r:id="rId1"/></sheets></workbook>')
        z.writestr("xl/_rels/workbook.xml.rels", '<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>')
        z.writestr("xl/worksheets/sheet1.xml", sheet)


SALES = """month,region,amount
2026-01,North,1200
2026-02,North,950
2026-03,South,1430
2026-04,East,800
2026-05,West,1100
2026-06,North,1325
2026-07,South,990
2026-08,East,1210
2026-09,West,875
2026-10,North,1500
2026-11,South,1045
2026-12,East,1180
"""  # 12 rows, amounts sum to 13605


def project():
    b = "project"
    w(b, "README.md", "# Weatherly\n\nWeatherly is a small service that collects readings from garden sensors.\n\n## Running\n\nStart it with `python -m weatherly`. The service listens on port 8080 and stores readings in `data/`.\n\n## Notes\n\nSensors send a reading every 5 minutes. The server will recieve and store each one.\n")
    w(b, "config.json", '{\n  "name": "weatherly",\n  "port": 8080,\n  "log_level": "info",\n  "retention_days": 30\n}\n')
    w(b, "settings.ini", "[app]\nname = weatherly\ndebug = true\nworkers = 4\n\n[storage]\npath = data/\n")
    w(b, "data/sales.csv", SALES)
    w(b, "notes/meeting.md", "# Weekly meeting\n\n- Sensor batch 2 ships next month.\n- Ana will update the dashboard.\n")
    w(b, "notes/planning.md", "# Planning\n\nThe budget deadline is 2027-03-15. All team leads send their numbers to Omar before then.\n\nHiring: one more firmware engineer.\n")
    w(b, "notes/ideas.md", "# Ideas\n\n- Solar-powered sensors\n- Frost alerts by SMS\n")
    w(b, "src/utils.py", 'def calc_total(items):\n    """Sum of item prices."""\n    return sum(items)\n\n\ndef average(items):\n    return calc_total(items) / len(items) if items else 0\n\n\ndef report(items):\n    return f"total={calc_total(items)} avg={average(items):.2f}"\n')


def documents():
    b = "documents"
    docx(b, "reports/q3.docx", [
        "Q3 Business Review",
        "Revenue grew steadily across all regions this quarter.",
        "Total revenue for Q3 was $4.2 million, up 12% from Q2.",
        "Headcount rose to 48. The new Lisbon office opened in August.",
    ])
    xlsx(b, "data/inventory.xlsx", [
        ["Item", "Units", "Warehouse"],
        ["Widget A", 120, "North"],
        ["Widget B", 37, "South"],
        ["Gadget C", 5, "North"],
        ["Gizmo D", 64, "East"],
    ])
    w(b, "README.md", "Company documents for review.\n")


def logs():
    b = "logs"
    rnd = random.Random(7)
    files = {"app/2026-12-01.log": 3, "app/2026-12-02.log": 9, "app/2026-12-03.log": 1, "worker/w1.log": 4, "worker/w2.log": 2, "worker/old/w0.log": 0, "api.log": 5}
    for rel, errors in files.items():
        lines = []
        for i in range(30):
            lines.append(f"2026-12-0{rnd.randint(1, 3)} 10:{i:02d}:00 INFO request handled in {rnd.randint(5, 90)} ms")
        for _ in range(errors):
            lines.insert(rnd.randint(0, len(lines)), "2026-12-02 11:00:00 ERROR upstream timeout")
        w(b, f"logs/{rel}", "\n".join(lines) + "\n")
    w(b, "logs/README.txt", "Logs from the staging cluster.\n")  # not a .log file


def tests_fixture(name, src, tests):
    for rel, text in src.items():
        w(name, f"src/{rel}", text)
    w(name, "tests/__init__.py", "")
    w(name, "tests/test_main.py", "import sys, os\nsys.path.insert(0, os.path.join(os.path.dirname(__file__), '..', 'src'))\n" + tests)
    w(name, "README.md", "Run the tests with: python3 -m unittest discover -s tests\n")


def code():
    tests_fixture("code-mean", {"stats.py": "def mean(xs):\n    if not xs:\n        raise ValueError('empty')\n    return sum(xs) / (len(xs) - 1)\n\n\ndef spread(xs):\n    return max(xs) - min(xs)\n"},
                  "import unittest\nfrom stats import mean, spread\n\nclass T(unittest.TestCase):\n    def test_mean(self):\n        self.assertEqual(mean([2, 4, 6]), 4)\n        self.assertEqual(mean([5]), 5)\n    def test_spread(self):\n        self.assertEqual(spread([3, 9, 1]), 8)\n    def test_empty(self):\n        with self.assertRaises(ValueError):\n            mean([])\n")
    tests_fixture("code-words", {"text.py": "def reverse_words(s):\n    \"\"\"'hello big world' -> 'world big hello'\"\"\"\n    return ' '.join(s.split(' ')[::1])\n\n\ndef count_words(s):\n    return len(s.split())\n"},
                  "import unittest\nfrom text import reverse_words, count_words\n\nclass T(unittest.TestCase):\n    def test_reverse(self):\n        self.assertEqual(reverse_words('hello big world'), 'world big hello')\n        self.assertEqual(reverse_words('one'), 'one')\n    def test_count(self):\n        self.assertEqual(count_words('a b  c'), 3)\n")
    tests_fixture("code-fizzbuzz", {"fizz.py": "def fizzbuzz(n):\n    if n % 3 == 0:\n        return 'Fizz'\n    if n % 5 == 0:\n        return 'Buzz'\n    if n % 15 == 0:\n        return 'FizzBuzz'\n    return str(n)\n"},
                  "import unittest\nfrom fizz import fizzbuzz\n\nclass T(unittest.TestCase):\n    def test_values(self):\n        self.assertEqual([fizzbuzz(i) for i in (1, 3, 5, 15, 30, 7)], ['1', 'Fizz', 'Buzz', 'FizzBuzz', 'FizzBuzz', '7'])\n")
    tests_fixture("code-dates", {"dates.py": "def parse_date(s):\n    \"\"\"Parse 'YYYY-MM-DD' into (year, month, day).\"\"\"\n    y, m, d = s.split('-')\n    return int(y), int(d), int(m)\n\n\ndef is_leap(year):\n    return year % 4 == 0 and (year % 100 != 0 or year % 400 == 0)\n"},
                  "import unittest\nfrom dates import parse_date, is_leap\n\nclass T(unittest.TestCase):\n    def test_parse(self):\n        self.assertEqual(parse_date('2026-03-15'), (2026, 3, 15))\n    def test_leap(self):\n        self.assertTrue(is_leap(2024))\n        self.assertFalse(is_leap(1900))\n        self.assertTrue(is_leap(2000))\n")
    tests_fixture("code-slugify", {"slug.py": "def slugify(title):\n    \"\"\"'Hello, World!' -> 'hello-world': lowercase, words joined by '-', punctuation dropped.\"\"\"\n    raise NotImplementedError\n"},
                  "import unittest\nfrom slug import slugify\n\nclass T(unittest.TestCase):\n    def test_basic(self):\n        self.assertEqual(slugify('Hello, World!'), 'hello-world')\n    def test_spaces(self):\n        self.assertEqual(slugify('  Many   spaces here '), 'many-spaces-here')\n    def test_digits(self):\n        self.assertEqual(slugify('Top 10 Tips'), 'top-10-tips')\n")
    tests_fixture("code-discount", {
        "settings.py": "# Discount rate for members, as a fraction (0.1 means 10%).\nMEMBER_DISCOUNT = 10\n",
        "pricing.py": "from settings import MEMBER_DISCOUNT\n\n\ndef final_price(price, member):\n    if member:\n        return round(price * (1 - MEMBER_DISCOUNT), 2)\n    return price\n",
    }, "import unittest\nfrom pricing import final_price\n\nclass T(unittest.TestCase):\n    def test_member(self):\n        self.assertEqual(final_price(100, True), 90)\n        self.assertEqual(final_price(19.99, True), 17.99)\n    def test_guest(self):\n        self.assertEqual(final_price(100, False), 100)\n")


def organize():
    for f in ["invoice-march.pdf", "contract.docx", "holiday.jpg", "screenshot.png", "backup.zip", "photos-2025.zip", "notes.txt"]:
        w("downloads", f"downloads/{f}", f"{f}\n")
    for f in ["Beach Day.JPG", "Mountain View.jpg", "City Lights At Night.png"]:
        w("photos", f"photos/{f}", f"{f}\n")
    for f in ["2025-q1.md", "2025-q4.md", "2025-summary.md", "2026-q1.md", "template.md"]:
        w("reports", f"reports/{f}", f"# {f}\n")


def big():
    b = "big"
    rnd = random.Random(42)
    rows = ["id,sensor,temperature_c,humidity"]
    for i in range(1, 3001):
        t = 47.3 if i == 2001 else round(rnd.uniform(5, 35), 1)
        rows.append(f"{i},s{rnd.randint(1, 9)},{t},{rnd.randint(20, 90)}")
    w(b, "data/big_readings.csv", "\n".join(rows) + "\n")
    lines = []
    for i in range(1, 3001):
        if i in (400, 1700):
            lines.append(f"2026-12-10 03:{i % 60:02d}:00 FATAL disk /dev/sdb{i % 3} not responding")
        elif i == 2650:
            lines.append("2026-12-10 07:12:44 FATAL out of memory in worker 7")
        else:
            lines.append(f"2026-12-10 0{i % 10}:{i % 60:02d}:00 INFO tick {i} queue={rnd.randint(0, 50)}")
    w(b, "logs/server.log", "\n".join(lines) + "\n")


if __name__ == "__main__":
    # Written by hand, not by this script: keep them.
    keep = {"library", "branches"}
    for d in ROOT.iterdir() if ROOT.exists() else []:
        if d.name not in keep:
            shutil.rmtree(d) if d.is_dir() else d.unlink()
    for f in (project, documents, logs, code, organize, big):
        f()
    print(f"fixtures written to {ROOT}")
