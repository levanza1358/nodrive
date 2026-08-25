import json
import sys

state = json.load(open('state/state.json', encoding='utf-8'))
dirs = state.get('directories', {})
files = state.get('files', {})

exp_dirs = [p for p, v in dirs.items() if v.get('deleted') and v.get('explicitly_trashed')]
rec_dirs = [p for p, v in dirs.items() if v.get('deleted') and v.get('recycled')]
exp_files = [p for p, v in files.items() if v.get('explicitly_trashed')]
rec_files = [p for p, v in files.items() if v.get('recycled')]

print('directories total      :', len(dirs))
print('recycled dirs          :', len(rec_dirs))
print('explicit (trash) dirs  :', len(exp_dirs), sorted(exp_dirs)[:10])
print('files total            :', len(files))
print('recycled files         :', len(rec_files))
print('explicit (trash) files :', len(exp_files), sorted(exp_files)[:5])
print('=> trash rows expected :', len(exp_dirs) + len(exp_files))
