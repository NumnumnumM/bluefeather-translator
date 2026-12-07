"""Export the Windows app icon from the same paths used in the UI."""

from pathlib import Path

from selection_translate.vector_icons import write_brand_ico


if __name__ == "__main__":
    assets = Path(__file__).with_name("selection_translate") / "assets"
    write_brand_ico(assets / "translator.ico")
