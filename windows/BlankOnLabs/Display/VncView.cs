using System.IO;
using System.Runtime.InteropServices;
using System.Threading.Channels;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Input;
using System.Windows.Media;
using System.Windows.Media.Imaging;
using BlankOnLabs.Core.Rfb;

namespace BlankOnLabs.Display;

/// <summary>
/// A VM's screen: the RFB framebuffer in a WriteableBitmap, scaled to fit
/// (letterboxed on black), with keyboard, mouse and wheel forwarded and the
/// guest's pointer as this control's cursor (an arrow until the guest sends
/// one). The protocol runs on the thread pool; frames are coalesced and only
/// the newest is drawn on the UI thread.
/// </summary>
public sealed class VncView : Border
{
    private readonly Image _image = new() { Stretch = Stretch.Uniform };
    private readonly RfbInput _input = new();
    private WriteableBitmap? _bitmap;
    private ChannelWriter<byte[]>? _commands;
    private FrameSlot _slot = new();
    private int _generation;
    private Cursor? _guestCursor;

    public VncView()
    {
        Background = Brushes.Black;
        Focusable = true;
        FocusVisualStyle = null;
        ClipToBounds = true;
        RenderOptions.SetBitmapScalingMode(_image, BitmapScalingMode.Linear);
        Child = _image;
        Cursor = Cursors.Arrow;
        // Tab and arrows go to the guest, not to WPF's focus navigation.
        KeyboardNavigation.SetTabNavigation(this, KeyboardNavigationMode.None);
        KeyboardNavigation.SetDirectionalNavigation(this, KeyboardNavigationMode.None);
    }

    /// <summary>The session ended: null if it closed normally, else why.</summary>
    public event Action<string?>? Closed;

    /// <summary>The remote screen size, once known.</summary>
    public (int Width, int Height)? ScreenSize { get; private set; }

    /// <summary>Starts a session over <paramref name="stream"/> (replacing any current one); the stream is disposed at the end.</summary>
    public void Connect(Stream stream)
    {
        _commands?.TryComplete();
        var generation = ++_generation;
        var commands = Channel.CreateUnbounded<byte[]>(new UnboundedChannelOptions { SingleReader = true });
        _commands = commands.Writer;
        var slot = _slot = new FrameSlot();
        _input.Reset();
        ScreenSize = null;
        _bitmap = null;
        _image.Source = null;
        SetGuestCursor(null);

        Task.Run(async () =>
        {
            string? error = null;
            try
            {
                await RfbSession.RunAsync(stream, commands.Reader, commands.Writer,
                    fb =>
                    {
                        // Notify only if the UI took the previous frame.
                        if (slot.Put(fb))
                        {
                            Dispatcher.BeginInvoke(() => DrawFrame(generation));
                        }
                    },
                    c => Dispatcher.BeginInvoke(() =>
                    {
                        if (generation == _generation)
                        {
                            SetGuestCursor(c);
                        }
                    }));
            }
            catch (Exception e) when (e is RfbException or IOException or ObjectDisposedException or InvalidOperationException)
            {
                error = e.Message;
            }
            finally
            {
                await stream.DisposeAsync();
            }
            await Dispatcher.BeginInvoke(() =>
            {
                if (generation == _generation)
                {
                    OnClosed(error);
                }
            });
        });
    }

    /// <summary>Ends the session; <see cref="Closed"/> then runs with null.</summary>
    public void Disconnect() => _commands?.TryComplete();

    public void Send(byte[]? msg)
    {
        if (msg is not null)
        {
            _commands?.TryWrite(msg);
        }
    }

    public void Send(IEnumerable<byte[]> msgs)
    {
        foreach (var m in msgs)
        {
            Send(m);
        }
    }

    public void SendCtrlAltDel() => Send(RfbInput.CtrlAltDel());

    private void DrawFrame(int generation)
    {
        if (generation != _generation)
        {
            return;
        }
        var f = _slot.Take();
        if (f is null)
        {
            return;
        }
        if (f.Width > 0 && f.Height > 0)
        {
            if (_bitmap is null || _bitmap.PixelWidth != f.Width || _bitmap.PixelHeight != f.Height)
            {
                _bitmap = new WriteableBitmap(f.Width, f.Height, 96, 96, PixelFormats.Bgr32, null);
                _image.Source = _bitmap;
            }
            _bitmap.WritePixels(new Int32Rect(0, 0, f.Width, f.Height), f.Data, f.Stride, 0);
            ScreenSize = (f.Width, f.Height);
        }
        _slot.Recycle(f);
    }

    private void SetGuestCursor(CursorImage? c)
    {
        var old = _guestCursor;
        _guestCursor = null;
        if (c is { IsEmpty: false })
        {
            try
            {
                using var ms = new MemoryStream(CursorFile.Build(c));
                _guestCursor = new Cursor(ms);
            }
            catch (Exception e) when (e is IOException or ArgumentException or COMException or UnauthorizedAccessException)
            {
                // Keep the arrow.
            }
        }
        Cursor = _guestCursor ?? Cursors.Arrow;
        old?.Dispose();
    }

    private void OnClosed(string? error)
    {
        _commands = null;
        _image.Source = null;
        _bitmap = null;
        ScreenSize = null;
        _input.Reset();
        SetGuestCursor(null);
        Closed?.Invoke(error);
    }

    // ------------------------------------------------------------- input

    private (int X, int Y)? Map(Point p)
    {
        if (ScreenSize is not { } s)
        {
            return null;
        }
        return RfbProtocol.ViewToFramebuffer(p.X, p.Y, ActualWidth, ActualHeight, s.Width, s.Height);
    }

    protected override void OnMouseMove(MouseEventArgs e)
    {
        base.OnMouseMove(e);
        if (Map(e.GetPosition(this)) is { } p)
        {
            Send(_input.MoveTo(p.X, p.Y));
        }
    }

    private static int ButtonNumber(MouseButton b) => b switch
    {
        MouseButton.Left => 1,
        MouseButton.Middle => 2,
        MouseButton.Right => 3,
        _ => 0,
    };

    protected override void OnMouseDown(MouseButtonEventArgs e)
    {
        base.OnMouseDown(e);
        Focus();
        CaptureMouse();
        if (Map(e.GetPosition(this)) is { } p)
        {
            Send(_input.Button(ButtonNumber(e.ChangedButton), true, p.X, p.Y));
        }
        e.Handled = true;
    }

    protected override void OnMouseUp(MouseButtonEventArgs e)
    {
        base.OnMouseUp(e);
        if (Map(e.GetPosition(this)) is { } p)
        {
            Send(_input.Button(ButtonNumber(e.ChangedButton), false, p.X, p.Y));
        }
        if (_input.ButtonMask == 0)
        {
            ReleaseMouseCapture();
        }
        e.Handled = true;
    }

    protected override void OnMouseWheel(MouseWheelEventArgs e)
    {
        base.OnMouseWheel(e);
        if (ScreenSize is not null)
        {
            // 120 per notch; positive is away from the user (up).
            Send(_input.Scroll(0, -e.Delta / 120.0));
        }
        e.Handled = true;
    }

    protected override void OnPreviewKeyDown(KeyEventArgs e)
    {
        base.OnPreviewKeyDown(e);
        Key(e, true);
    }

    protected override void OnPreviewKeyUp(KeyEventArgs e)
    {
        base.OnPreviewKeyUp(e);
        Key(e, false);
    }

    private void Key(KeyEventArgs e, bool down)
    {
        if (_commands is null)
        {
            return;
        }
        var key = e.Key switch
        {
            System.Windows.Input.Key.System => e.SystemKey,
            System.Windows.Input.Key.ImeProcessed => e.ImeProcessedKey,
            System.Windows.Input.Key.DeadCharProcessed => e.DeadCharProcessedKey,
            var k => k,
        };
        var vk = KeyInterop.VirtualKeyFromKey(key);
        if (vk == 0)
        {
            return;
        }
        var keysym = Keysyms.FromVirtualKey(vk, false, Native.UnshiftedChar(vk));
        Send(_input.Key(vk, keysym, down));
        // Everything goes to the guest: Tab, arrows, Alt, F10…
        e.Handled = true;
    }

    protected override void OnLostKeyboardFocus(KeyboardFocusChangedEventArgs e)
    {
        base.OnLostKeyboardFocus(e);
        ReleaseAll();
    }

    protected override void OnLostMouseCapture(MouseEventArgs e)
    {
        base.OnLostMouseCapture(e);
        if (_input.ButtonMask != 0)
        {
            ReleaseAll();
        }
    }

    /// <summary>Releases every key and button we think is held (focus lost, window deactivated).</summary>
    public void ReleaseAll() => Send(_input.ReleaseAll());
}

internal static class Native
{
    private const uint MapVkToChar = 2;

    [DllImport("user32.dll", EntryPoint = "MapVirtualKeyW")]
    private static extern uint MapVirtualKey(uint code, uint mapType);

    /// <summary>The key's unshifted character in the current keyboard layout; null for none (or a dead key).</summary>
    public static char? UnshiftedChar(int vk)
    {
        var r = MapVirtualKey((uint)vk, MapVkToChar);
        if (r == 0 || (r & 0x80000000) != 0)
        {
            return null;
        }
        return (char)(r & 0xffff);
    }
}
