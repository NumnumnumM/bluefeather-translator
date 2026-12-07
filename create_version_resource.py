"""Generate the PyInstaller Windows version resource from the app release identity."""

from pathlib import Path
import sys

work = Path(__file__).resolve().parent
sys.path.insert(0, str(work / "selection_translate"))
from release_info import APP_VERSION, AUTHOR, CONTACT_EMAIL, PRODUCT_NAME

numbers = (*map(int, APP_VERSION.split(".")), 0)
strings = {
    "FileDescription": PRODUCT_NAME,
    "FileVersion": APP_VERSION,
    "InternalName": "HyMT-Translate",
    "OriginalFilename": "HyMT-Translate.exe",
    "ProductName": PRODUCT_NAME,
    "ProductVersion": APP_VERSION,
    "Comments": f"作者 {AUTHOR} · 联系邮箱 {CONTACT_EMAIL}",
}
rows = "\n".join(f"      StringStruct({key!r}, {value!r})," for key, value in strings.items())
resource = f"""# UTF-8
VSVersionInfo(
  ffi=FixedFileInfo(filevers={numbers}, prodvers={numbers}, mask=0x3f, flags=0,
                    OS=0x40004, fileType=0x1, subtype=0, date=(0, 0)),
  kids=[
    StringFileInfo([StringTable('080404B0', [
{rows}
    ])]),
    VarFileInfo([VarStruct('Translation', [0x0804, 1200])]),
  ],
)
"""
(work / "HyMT-Translate-version.txt").write_text(resource, encoding="utf-8")
