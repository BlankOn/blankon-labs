using Blankonlabs.V1;
using Google.Protobuf;
using Grpc.Core;

namespace BlankOnLabs.Core;

/// <summary>
/// The VmDisplay call as a byte stream (like crates/client's
/// <c>vm_display</c>): reads return the bytes of the master's messages,
/// writes become messages. The first message, naming the VM, has been sent
/// before this is made. Disposing ends the call.
/// </summary>
public sealed class GrpcDuplexStream : Stream
{
    private readonly IAsyncStreamReader<DisplayData> _reader;
    private readonly IClientStreamWriter<DisplayData> _writer;
    private readonly IDisposable? _call;
    private readonly SemaphoreSlim _writeLock = new(1, 1);
    private readonly CancellationTokenSource _disposed = new();
    private ReadOnlyMemory<byte> _pending;
    private bool _eof;
    private Task<bool>? _firstMove;

    /// <param name="firstMove">A MoveNext already started on <paramref name="reader"/>, awaited by the first read.</param>
    public GrpcDuplexStream(IAsyncStreamReader<DisplayData> reader, IClientStreamWriter<DisplayData> writer, IDisposable? call, Task<bool>? firstMove = null)
    {
        _firstMove = firstMove;
        _reader = reader;
        _writer = writer;
        _call = call;
    }

    public override bool CanRead => true;
    public override bool CanWrite => true;
    public override bool CanSeek => false;
    public override long Length => throw new NotSupportedException();
    public override long Position { get => throw new NotSupportedException(); set => throw new NotSupportedException(); }

    public override async ValueTask<int> ReadAsync(Memory<byte> buffer, CancellationToken cancellationToken = default)
    {
        if (buffer.Length == 0)
        {
            return 0;
        }
        while (_pending.IsEmpty)
        {
            if (_eof)
            {
                return 0;
            }
            using var cts = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken, _disposed.Token);
            try
            {
                var move = _firstMove ?? _reader.MoveNext(cts.Token);
                _firstMove = null;
                if (!await move.ConfigureAwait(false))
                {
                    _eof = true;
                    return 0;
                }
            }
            catch (RpcException e) when (e.StatusCode == StatusCode.Cancelled && _disposed.IsCancellationRequested)
            {
                _eof = true;
                return 0;
            }
            catch (RpcException e)
            {
                throw new IOException(MasterException.From(e).Message, e);
            }
            _pending = _reader.Current.Data.Memory;
        }
        var n = Math.Min(buffer.Length, _pending.Length);
        _pending[..n].CopyTo(buffer);
        _pending = _pending[n..];
        return n;
    }

    public override int Read(byte[] buffer, int offset, int count) =>
        ReadAsync(buffer.AsMemory(offset, count)).AsTask().GetAwaiter().GetResult();

    public override Task<int> ReadAsync(byte[] buffer, int offset, int count, CancellationToken cancellationToken) =>
        ReadAsync(buffer.AsMemory(offset, count), cancellationToken).AsTask();

    public override async ValueTask WriteAsync(ReadOnlyMemory<byte> buffer, CancellationToken cancellationToken = default)
    {
        if (buffer.IsEmpty)
        {
            return;
        }
        await _writeLock.WaitAsync(cancellationToken).ConfigureAwait(false);
        try
        {
            ObjectDisposedException.ThrowIf(_disposed.IsCancellationRequested, this);
            await _writer.WriteAsync(new DisplayData { Data = ByteString.CopyFrom(buffer.Span) }, cancellationToken).ConfigureAwait(false);
        }
        catch (RpcException e)
        {
            throw new IOException(MasterException.From(e).Message, e);
        }
        catch (InvalidOperationException e)
        {
            // Writing after the call finished.
            throw new IOException("the screen connection is closed", e);
        }
        finally
        {
            _writeLock.Release();
        }
    }

    public override void Write(byte[] buffer, int offset, int count) =>
        WriteAsync(buffer.AsMemory(offset, count)).AsTask().GetAwaiter().GetResult();

    public override Task WriteAsync(byte[] buffer, int offset, int count, CancellationToken cancellationToken) =>
        WriteAsync(buffer.AsMemory(offset, count), cancellationToken).AsTask();

    public override void Flush()
    {
    }

    public override Task FlushAsync(CancellationToken cancellationToken) => Task.CompletedTask;

    public override long Seek(long offset, SeekOrigin origin) => throw new NotSupportedException();
    public override void SetLength(long value) => throw new NotSupportedException();

    protected override void Dispose(bool disposing)
    {
        if (disposing && !_disposed.IsCancellationRequested)
        {
            _disposed.Cancel();
            try
            {
                // Tell the master we're done, then drop the call.
                _ = _writer.CompleteAsync().ContinueWith(t => _ = t.Exception, TaskScheduler.Default);
            }
            catch (InvalidOperationException)
            {
            }
            _call?.Dispose();
        }
        base.Dispose(disposing);
    }
}
