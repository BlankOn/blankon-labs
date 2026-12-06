namespace BlankOnLabs.Core.Rfb;

/// <summary>
/// Windows virtual-key codes → X keysyms for RFB key events. Letters are
/// sent lowercase and digits/punctuation unshifted: Shift travels as its
/// own key, and the guest applies it (works with QEMU's VNC server).
/// </summary>
public static class Keysyms
{
    // Windows virtual keys (winuser.h) that need a table entry.
    public const int VkBack = 0x08, VkTab = 0x09, VkClear = 0x0C, VkReturn = 0x0D;
    public const int VkShift = 0x10, VkControl = 0x11, VkMenu = 0x12, VkPause = 0x13, VkCapital = 0x14;
    public const int VkEscape = 0x1B, VkSpace = 0x20, VkPrior = 0x21, VkNext = 0x22, VkEnd = 0x23, VkHome = 0x24;
    public const int VkLeft = 0x25, VkUp = 0x26, VkRight = 0x27, VkDown = 0x28;
    public const int VkSnapshot = 0x2C, VkInsert = 0x2D, VkDelete = 0x2E;
    public const int VkLWin = 0x5B, VkRWin = 0x5C, VkApps = 0x5D;
    public const int VkNumpad0 = 0x60, VkNumpad9 = 0x69, VkMultiply = 0x6A, VkAdd = 0x6B, VkSeparator = 0x6C;
    public const int VkSubtract = 0x6D, VkDecimal = 0x6E, VkDivide = 0x6F;
    public const int VkF1 = 0x70, VkF12 = 0x7B, VkF24 = 0x87;
    public const int VkNumLock = 0x90, VkScroll = 0x91;
    public const int VkLShift = 0xA0, VkRShift = 0xA1, VkLControl = 0xA2, VkRControl = 0xA3, VkLMenu = 0xA4, VkRMenu = 0xA5;

    private static readonly Dictionary<int, uint> Table = new()
    {
        [VkBack] = 0xff08, // BackSpace
        [VkTab] = 0xff09,
        [VkClear] = 0xff0b,
        [VkReturn] = 0xff0d,
        [VkPause] = 0xff13,
        [VkScroll] = 0xff14, // Scroll_Lock
        [VkEscape] = 0xff1b,
        [VkSpace] = 0x0020,
        [VkHome] = 0xff50,
        [VkLeft] = 0xff51,
        [VkUp] = 0xff52,
        [VkRight] = 0xff53,
        [VkDown] = 0xff54,
        [VkPrior] = 0xff55, // Page_Up
        [VkNext] = 0xff56, // Page_Down
        [VkEnd] = 0xff57,
        [VkSnapshot] = 0xff61, // Print
        [VkInsert] = 0xff63,
        [VkApps] = 0xff67, // Menu
        [VkNumLock] = 0xff7f,
        [VkMultiply] = 0xffaa,
        [VkAdd] = 0xffab,
        [VkSeparator] = 0xffac,
        [VkSubtract] = 0xffad,
        [VkDecimal] = 0xffae,
        [VkDivide] = 0xffaf,
        [VkCapital] = 0xffe5, // Caps_Lock
        [VkLShift] = 0xffe1,
        [VkRShift] = 0xffe2,
        [VkLControl] = 0xffe3,
        [VkRControl] = 0xffe4,
        [VkLMenu] = 0xffe9, // Alt_L
        [VkRMenu] = 0xffea, // Alt_R (AltGr arrives as LControl + RMenu, sent as is)
        [VkLWin] = 0xffeb, // Super_L
        [VkRWin] = 0xffec,
        [VkDelete] = 0xffff,
    };

    /// <summary>
    /// The keysym for a key; 0 if there is none.
    /// </summary>
    /// <param name="vk">The Windows virtual-key code.</param>
    /// <param name="extended">The key's extended flag (right Ctrl/Alt, numpad Enter).</param>
    /// <param name="character">
    /// The key's unshifted character in the current layout (from
    /// MapVirtualKey(vk, MAPVK_VK_TO_CHAR)), for punctuation keys; null if none.
    /// </param>
    public static uint FromVirtualKey(int vk, bool extended = false, char? character = null)
    {
        switch (vk)
        {
            case VkReturn:
                return extended ? 0xff8dU : 0xff0dU; // KP_Enter
            case VkShift:
                return 0xffe1;
            case VkControl:
                return extended ? 0xffe4U : 0xffe3U;
            case VkMenu:
                return extended ? 0xffeaU : 0xffe9U;
            case >= 'A' and <= 'Z':
                return (uint)char.ToLowerInvariant((char)vk);
            case >= '0' and <= '9':
                return (uint)vk;
            case >= VkNumpad0 and <= VkNumpad9:
                return (uint)(0xffb0 + vk - VkNumpad0); // KP_0..KP_9
            case >= VkF1 and <= VkF24:
                return (uint)(0xffbe + vk - VkF1); // F1..F24
        }
        if (Table.TryGetValue(vk, out var sym))
        {
            return sym;
        }
        return character is { } c ? FromChar(c) : 0;
    }

    /// <summary>A printable character's keysym: Latin-1 as is, other Unicode as 0x01000000 + code point.</summary>
    public static uint FromChar(char c)
    {
        if (char.IsControl(c) || char.IsSurrogate(c))
        {
            return 0;
        }
        c = char.ToLowerInvariant(c);
        return c <= 0xff ? c : 0x01000000u + c;
    }
}
