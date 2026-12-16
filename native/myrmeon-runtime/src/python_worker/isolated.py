# Compiled into the Worker. No code or path is loaded from the JSONL stream.
import os
import sys
import msvcrt
import stat
import types


def inherited(number):
    fd = msvcrt.open_osfhandle(int(number), os.O_RDONLY | os.O_BINARY)
    return os.fdopen(fd, 'rb')


def module(name, number):
    target = types.ModuleType(name)
    target.__file__ = name + '.py'
    sys.modules[name] = target
    with inherited(number) as stream:
        exec(compile(stream.read(), target.__file__, 'exec'), target.__dict__)
    return target


class Source:
    suffix = '.py'

    def __init__(self, number):
        self.stream = inherited(number)

    def is_file(self):
        return stat.S_ISREG(os.fstat(self.stream.fileno()).st_mode)

    def read_bytes(self):
        with self.stream as stream:
            return stream.read()

    def __str__(self):
        return 'strategy.py'


try:
    _, sdk, runner, handle, name, version, digest, keys = sys.argv
    sys.argv = ['myrmeon_callback_host.py']
    module('myrmeon_strategy', sdk)
    host = module('myrmeon_callback_host', runner)
    source = Source(handle)
    identity = dict(name=name, version=int(version), source_sha256=digest)
    # The same host verifies the step and the exact source bytes as in Paper.
    host.arguments = lambda: (source, identity, set(keys.split(',')))
    host.main()
except BaseException:
    os._exit(1)
