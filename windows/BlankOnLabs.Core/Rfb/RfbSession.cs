using System.Threading.Channels;

namespace BlankOnLabs.Core.Rfb;

/// <summary>
/// A whole VNC session over a stream: handshake, setup, then reading
/// server messages and writing client messages until either side stops.
/// </summary>
public static class RfbSession
{
    /// <summary>
    /// Runs the session. <paramref name="commands"/> carries client messages
    /// (input from the UI); the session also writes its own update requests
    /// to <paramref name="commandWriter"/>. <paramref name="onFrame"/> runs on
    /// the session's thread after setup and after every complete
    /// FramebufferUpdate (copy what you need: the buffer changes afterwards);
    /// <paramref name="onCursor"/> when the guest's pointer changes.
    ///
    /// Returns normally when the server closes the stream between messages,
    /// or when <paramref name="commands"/> is completed (a local disconnect).
    /// Throws <see cref="RfbException"/>/IOException on errors.
    /// </summary>
    public static async Task RunAsync(
        Stream stream,
        ChannelReader<byte[]> commands,
        ChannelWriter<byte[]> commandWriter,
        Action<Framebuffer> onFrame,
        Action<CursorImage> onCursor,
        CancellationToken ct = default)
    {
        using var cts = CancellationTokenSource.CreateLinkedTokenSource(ct);
        // A local disconnect during the handshake ends it.
        _ = commands.Completion.ContinueWith(_ => cts.Cancel(), TaskScheduler.Default);

        var reader = new RfbReader(stream);
        ServerInit init;
        try
        {
            init = await RfbProtocol.HandshakeAsync(reader, stream, cts.Token).ConfigureAwait(false);
        }
        catch (OperationCanceledException) when (!ct.IsCancellationRequested)
        {
            return;
        }

        var fb = new Framebuffer(init.Width, init.Height);
        var setup = new List<byte>();
        setup.AddRange(RfbProtocol.SetPixelFormat());
        setup.AddRange(RfbProtocol.SetEncodings(RfbProtocol.Encodings));
        setup.AddRange(RfbProtocol.UpdateRequest(false, 0, 0, init.Width, init.Height));
        await stream.WriteAsync(setup.ToArray(), cts.Token).ConfigureAwait(false);
        await stream.FlushAsync(cts.Token).ConfigureAwait(false);
        onFrame(fb);

        var readTask = Task.Run(async () =>
        {
            while (true)
            {
                var m = await RfbProtocol.ReadMessageAsync(reader, fb, cts.Token).ConfigureAwait(false);
                switch (m.Kind)
                {
                    case RfbProtocol.MessageKind.Update:
                        if (m.Cursor is { } c)
                        {
                            onCursor(c);
                        }
                        onFrame(fb);
                        if (!commandWriter.TryWrite(RfbProtocol.UpdateRequest(!m.Resized, 0, 0, fb.Width, fb.Height)))
                        {
                            return; // disconnected locally
                        }
                        break;
                    case RfbProtocol.MessageKind.Eof:
                        return;
                }
            }
        }, CancellationToken.None);

        var writeTask = Task.Run(async () =>
        {
            var batch = new List<byte>(256);
            while (await commands.WaitToReadAsync(cts.Token).ConfigureAwait(false))
            {
                batch.Clear();
                while (commands.TryRead(out var msg))
                {
                    batch.AddRange(msg);
                }
                if (batch.Count == 0)
                {
                    continue;
                }
                await stream.WriteAsync(batch.ToArray(), cts.Token).ConfigureAwait(false);
                await stream.FlushAsync(cts.Token).ConfigureAwait(false);
            }
        }, CancellationToken.None);

        var first = await Task.WhenAny(readTask, writeTask).ConfigureAwait(false);
        await cts.CancelAsync().ConfigureAwait(false);
        var other = first == readTask ? writeTask : readTask;
        _ = other.ContinueWith(t => _ = t.Exception, TaskScheduler.Default);
        try
        {
            await first.ConfigureAwait(false);
        }
        catch (OperationCanceledException) when (!ct.IsCancellationRequested)
        {
            // Our own cancellation after a local disconnect.
        }
        catch (EndOfStreamException e)
        {
            throw new RfbException(e.Message, e);
        }
    }
}

/// <summary>A framebuffer snapshot on its way to the UI thread.</summary>
public sealed class Frame
{
    internal Frame(int width, int height, byte[] data)
    {
        Width = width;
        Height = height;
        Data = data;
    }

    public int Width { get; internal set; }
    public int Height { get; internal set; }
    public int Stride => Width * Framebuffer.Bpp;
    /// <summary>B,G,R,X rows; may be longer than Stride*Height when reused.</summary>
    public byte[] Data { get; internal set; }
}

/// <summary>
/// Holds the newest frame for the UI. Frames are coalesced: if the UI falls
/// behind, older ones are overwritten and only the newest is drawn. Buffers
/// are reused.
/// </summary>
public sealed class FrameSlot
{
    private readonly Lock _gate = new();
    private Frame? _pending;
    private Frame? _spare;

    /// <summary>
    /// Copies the framebuffer into the slot. True if the slot was empty, i.e.
    /// the caller should ask the UI to draw (it isn't asked already).
    /// </summary>
    public bool Put(Framebuffer fb)
    {
        var size = fb.Width * fb.Height * Framebuffer.Bpp;
        lock (_gate)
        {
            var wasEmpty = _pending is null;
            var f = _pending ?? _spare;
            _spare = null;
            if (f is null || f.Data.Length < size)
            {
                f = new Frame(fb.Width, fb.Height, new byte[size]);
            }
            f.Width = fb.Width;
            f.Height = fb.Height;
            fb.Data.AsSpan(0, size).CopyTo(f.Data);
            _pending = f;
            return wasEmpty;
        }
    }

    /// <summary>The newest frame, or null; give it back with <see cref="Recycle"/> once drawn.</summary>
    public Frame? Take()
    {
        lock (_gate)
        {
            var f = _pending;
            _pending = null;
            return f;
        }
    }

    public void Recycle(Frame f)
    {
        lock (_gate)
        {
            _spare = f;
        }
    }
}
