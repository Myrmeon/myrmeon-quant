"""Initialize and read the external Myrmeon research method workspace."""
import re
import shutil
import sys
import tempfile
from pathlib import Path


METHODS = ('myrmeon-parent', 'myrmeon-context-management', 'myrmeon-strategy-operations')
INITIAL = '2.1.0-r7'
PROGRAM_ROOT = Path(__file__).resolve().parent.parent
REVISION = re.compile(r'[A-Za-z0-9][A-Za-z0-9._-]{0,79}')
MAX_DOCUMENT = 256 * 1024


def initialize(data_root: Path) -> bool:
    """Publish a complete new workspace in one rename. Preserve partial workspaces."""
    data_root.mkdir(parents=True, exist_ok=True)
    skills = data_root / 'skills'
    if skills.exists() or skills.is_symlink():
        return False
    with tempfile.TemporaryDirectory(prefix='.myrmeon-rsi-', dir=data_root) as folder:
        staged = Path(folder) / 'skills'
        entries = ['# Adopted Myrmeon research methods', '']
        for method in METHODS:
            relative = Path(method) / 'revisions' / INITIAL
            target = staged / relative
            shutil.copytree(Path(__file__).parent / 'skills' / method, target)
            entries.append(f'- [{method}]({(relative / "SKILL.md").as_posix()})')
        (staged / 'INDEX.md').write_text('\n'.join(entries) + '\n', encoding='utf-8')
        try:
            staged.rename(skills)
        except OSError:
            if skills.exists() or skills.is_symlink():
                return False
            raise
    return True


def read_document(data_root: Path, method: str | None = None, revision: str | None = None,
                  source: str = 'workspace') -> dict:
    """Read an adopted catalogue, retained revision, or explicitly selected program document."""
    if source == 'program':
        if revision is not None or (method is not None and method not in (*METHODS, "charter")):
            raise ValueError('Specify a packaged method without a retained revision, or omit it for AGENTS.md.')
        root = PROGRAM_ROOT
        relative = (Path('AGENTS.md') if method is None else Path('RSI-CHARTER.md')
                    if method == 'charter' else Path('mcp/skills') / method / 'SKILL.md')
    elif source == 'workspace':
        if (method is None) != (revision is None):
            raise ValueError('Specify both method and retained revision, or neither for the catalogue.')
        root = data_root.resolve(strict=True) / 'skills'
        if method is None:
            relative = Path('INDEX.md')
        else:
            if method not in METHODS or not REVISION.fullmatch(revision):
                raise ValueError('Invalid research method or retained revision.')
            relative = Path(method) / 'revisions' / revision / 'SKILL.md'
    else:
        raise ValueError('Invalid research document source.')
    expected = root / relative
    target = expected.resolve(strict=True)
    if target != expected or not target.is_file():
        raise ValueError('The research document must be a regular file at the declared location.')
    with target.open('rb') as stream:
        content = stream.read(MAX_DOCUMENT + 1)
    if len(content) > MAX_DOCUMENT:
        raise ValueError('The research method document exceeds the reading limit.')
    result = {'entry': relative.as_posix(), 'markdown': content.decode('utf-8')}
    if source == 'program':
        result['source'] = 'program'
    if method is None:
        result['packaged_methods'] = list(METHODS)
    return result


if __name__ == '__main__':
    initialize(Path(sys.argv[1]))
