namespace BlankOnLabs.Core.Rfb;

/// <summary>
/// Keyboard and pointer state of a screen view, turned into RFB messages.
/// Pure: the UI feeds events in and sends what comes out.
/// </summary>
public sealed class RfbInput
{
    /// <summary>Pressed keys (by the UI's key code) and the keysym sent for each, so releases match presses.</summary>
    private readonly List<(int Code, uint Keysym)> _keys = [];
    private byte _mask;
    private (int X, int Y) _pos;
    private double _scrollX;
    private double _scrollY;

    public const uint XkControlL = 0xffe3;
    public const uint XkAltL = 0xffe9;
    public const uint XkDelete = 0xffff;

    public byte ButtonMask => _mask;
    public (int X, int Y) Position => _pos;

    /// <summary>A key press or release; null when there's nothing to send.</summary>
    public byte[]? Key(int code, uint keysym, bool down)
    {
        uint sym;
        if (down)
        {
            sym = keysym;
            if (sym != 0 && !_keys.Any(k => k.Code == code))
            {
                _keys.Add((code, sym));
            }
        }
        else
        {
            var i = _keys.FindIndex(k => k.Code == code);
            if (i >= 0)
            {
                sym = _keys[i].Keysym;
                _keys.RemoveAt(i);
            }
            else
            {
                sym = keysym;
            }
        }
        return sym == 0 ? null : RfbProtocol.Key(down, sym);
    }

    public byte[] MoveTo(int x, int y)
    {
        _pos = (x, y);
        return RfbProtocol.Pointer(_mask, x, y);
    }

    /// <summary>Button 1 left, 2 middle, 3 right; null for others.</summary>
    public byte[]? Button(int button, bool down, int x, int y)
    {
        byte bit = button switch
        {
            1 => 1,
            2 => 2,
            3 => 4,
            _ => 0,
        };
        if (bit == 0)
        {
            return null;
        }
        _mask = down ? (byte)(_mask | bit) : (byte)(_mask & ~bit);
        return MoveTo(x, y);
    }

    /// <summary>
    /// Wheel movement in clicks (positive dy: down/towards the user,
    /// positive dx: right). Each whole click is a press and release of
    /// buttons 4/5 (6/7 sideways); fractions add up.
    /// </summary>
    public IReadOnlyList<byte[]> Scroll(double dx, double dy)
    {
        var msgs = new List<byte[]>();
        _scrollX += dx;
        _scrollY += dy;
        void Clicks(ref double acc, byte neg, byte pos)
        {
            while (acc >= 1)
            {
                msgs.Add(RfbProtocol.Pointer((byte)(_mask | pos), _pos.X, _pos.Y));
                msgs.Add(RfbProtocol.Pointer(_mask, _pos.X, _pos.Y));
                acc -= 1;
            }
            while (acc <= -1)
            {
                msgs.Add(RfbProtocol.Pointer((byte)(_mask | neg), _pos.X, _pos.Y));
                msgs.Add(RfbProtocol.Pointer(_mask, _pos.X, _pos.Y));
                acc += 1;
            }
        }
        Clicks(ref _scrollY, 8, 16);
        Clicks(ref _scrollX, 32, 64);
        return msgs;
    }

    /// <summary>Releases every key and button we think is held (on focus loss).</summary>
    public IReadOnlyList<byte[]> ReleaseAll()
    {
        var msgs = _keys.Select(k => RfbProtocol.Key(false, k.Keysym)).ToList();
        _keys.Clear();
        if (_mask != 0)
        {
            _mask = 0;
            msgs.Add(RfbProtocol.Pointer(0, _pos.X, _pos.Y));
        }
        return msgs;
    }

    /// <summary>Forgets everything (a new session).</summary>
    public void Reset()
    {
        _keys.Clear();
        _mask = 0;
        _pos = (0, 0);
        _scrollX = _scrollY = 0;
    }

    public static IReadOnlyList<byte[]> CtrlAltDel()
    {
        var msgs = new List<byte[]>();
        foreach (var down in new[] { true, false })
        {
            foreach (var k in new[] { XkControlL, XkAltL, XkDelete })
            {
                msgs.Add(RfbProtocol.Key(down, k));
            }
        }
        return msgs;
    }
}
