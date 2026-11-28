class _ImportReader:
    def __init__(self, fp):
        self.fp = fp
        self.canceled = False

    def read(self, size):
        if self.canceled:
            raise OSError("import canceled")
        chunk = self.fp.read(size)
        # The Python future and the engine's cancellation flag are updated on
        # different threads. Do not let a read that unblocks after cancellation
        # signal EOF and let the engine publish the import in that interval.
        if self.canceled:
            raise OSError("import canceled")
        return chunk
