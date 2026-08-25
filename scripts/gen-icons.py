"""Regenerate Windows/desktop icon assets from icons/icon.png."""
from pathlib import Path

from PIL import Image

base = Path('desktop-tauri/src-tauri/icons')
source = Image.open(base / 'icon.png').convert('RGBA')
if source.size != (256, 256):
    raise SystemExit(f'expected 256x256 source, got {source.size}')

png_targets = {
    '32x32.png': 32,
    '64x64.png': 64,
    '128x128.png': 128,
    '128x128@2x.png': 256,
    'Square30x30Logo.png': 30,
    'Square44x44Logo.png': 44,
    'Square71x71Logo.png': 71,
    'Square89x89Logo.png': 89,
    'Square107x107Logo.png': 107,
    'Square142x142Logo.png': 142,
    'Square150x150Logo.png': 150,
    'Square284x284Logo.png': 284,
    'Square310x310Logo.png': 310,
    'StoreLogo.png': 50,
}
for name, size in png_targets.items():
    source.resize((size, size), Image.LANCZOS).save(base / name, 'PNG')
    print(f'wrote {name} {size}x{size}')

ico_sizes = [(16, 16), (24, 24), (32, 32), (48, 48), (64, 64), (128, 128), (256, 256)]
source.save(base / 'icon.ico', format='ICO', sizes=ico_sizes)
print('wrote icon.ico with sizes', [s[0] for s in ico_sizes])
