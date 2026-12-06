using System.Runtime.Versioning;
using System.Security.Cryptography;
using System.Text;
using System.Text.Json.Nodes;

namespace BlankOnLabs.Core.Connection;

/// <summary>Protects a teacher's private key at rest.</summary>
public interface IKeyProtector
{
    /// <summary>Stored with the data, so a store knows how to read it back.</summary>
    string Name { get; }
    byte[] Protect(byte[] data);
    byte[] Unprotect(byte[] data);
}

/// <summary>No protection (Linux tests, and the probe).</summary>
public sealed class PlainKeyProtector : IKeyProtector
{
    public string Name => "none";
    public byte[] Protect(byte[] data) => data.ToArray();
    public byte[] Unprotect(byte[] data) => data.ToArray();
}

/// <summary>Windows DPAPI, for the current user only.</summary>
[SupportedOSPlatform("windows")]
public sealed class DpapiKeyProtector : IKeyProtector
{
    private static readonly byte[] Entropy = "BlankOnLabs connection key v1"u8.ToArray();

    public string Name => "dpapi";
    public byte[] Protect(byte[] data) => ProtectedData.Protect(data, Entropy, DataProtectionScope.CurrentUser);
    public byte[] Unprotect(byte[] data) => ProtectedData.Unprotect(data, Entropy, DataProtectionScope.CurrentUser);
}

/// <summary>An imported connection.</summary>
public sealed record StoredConnection(string Id, ConnectionFile File, string? LastAddress, DateTimeOffset ImportedAt);

/// <summary>Where imported connection files are kept.</summary>
public interface IConnectionStore
{
    /// <summary>Oldest first. Entries that can't be read are left out (see <see cref="Problems"/>).</summary>
    IReadOnlyList<StoredConnection> List();

    /// <summary>Why entries were left out by the last <see cref="List"/>.</summary>
    IReadOnlyList<string> Problems { get; }

    /// <summary>Adds a connection, replacing one for the same teacher and master; makes it current.</summary>
    StoredConnection Add(ConnectionFile file);

    void Remove(string id);

    /// <summary>The address that worked, tried first next time.</summary>
    void RememberAddress(string id, string address);

    /// <summary>The connection the app uses; null if none (or it was removed).</summary>
    string? CurrentId { get; set; }

    /// <summary>The current connection, else the newest one, else null.</summary>
    StoredConnection? Current();
}

/// <summary>
/// One JSON file per connection in a folder (%APPDATA%\BlankOnLabs on
/// Windows). The private key is stored protected by <see cref="IKeyProtector"/>.
/// </summary>
public sealed class FileConnectionStore : IConnectionStore
{
    private const string Suffix = ".connection.json";
    private const string CurrentFile = "current.txt";
    private readonly string _dir;
    private readonly IKeyProtector _protector;
    private List<string> _problems = [];

    public FileConnectionStore(string dir, IKeyProtector protector)
    {
        _dir = dir;
        _protector = protector;
    }

    /// <summary>%APPDATA%\BlankOnLabs with DPAPI on Windows; elsewhere ~/.config/BlankOnLabs without.</summary>
    public static FileConnectionStore ForCurrentUser()
    {
        var dir = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.ApplicationData), "BlankOnLabs");
        IKeyProtector p = OperatingSystem.IsWindows() ? new DpapiKeyProtector() : new PlainKeyProtector();
        return new FileConnectionStore(dir, p);
    }

    public string Directory => _dir;

    public IReadOnlyList<string> Problems => _problems;

    /// <summary>"budi@t14gen2", safe as a file name.</summary>
    public static string IdFor(ConnectionFile f)
    {
        var raw = $"{f.Teacher}@{f.MasterName}";
        var sb = new StringBuilder(raw.Length);
        foreach (var c in raw)
        {
            sb.Append(char.IsAsciiLetterOrDigit(c) || c is '.' or '-' or '_' or '@' ? c : '_');
        }
        return sb.ToString();
    }

    private string PathFor(string id) => Path.Combine(_dir, id + Suffix);

    public IReadOnlyList<StoredConnection> List()
    {
        var problems = new List<string>();
        var list = new List<StoredConnection>();
        if (System.IO.Directory.Exists(_dir))
        {
            foreach (var path in System.IO.Directory.EnumerateFiles(_dir, "*" + Suffix))
            {
                try
                {
                    list.Add(Read(path));
                }
                catch (Exception e) when (e is IOException or UnauthorizedAccessException or CryptographicException
                                              or FormatException or System.Text.Json.JsonException or ConnectionFileException
                                              or InvalidOperationException)
                {
                    problems.Add($"{Path.GetFileName(path)}: {e.Message}");
                }
            }
        }
        _problems = problems;
        return list.OrderBy(c => c.ImportedAt).ThenBy(c => c.Id, StringComparer.Ordinal).ToList();
    }

    private StoredConnection Read(string path)
    {
        var o = JsonNode.Parse(File.ReadAllText(path))?.AsObject() ?? throw new FormatException("empty file");
        var conn = o["connection"]?.AsObject() ?? throw new FormatException("no connection");
        var protection = o["protection"]?.GetValue<string>() ?? "none";
        if (protection != _protector.Name)
        {
            throw new InvalidOperationException($"the key is protected with “{protection}”, which isn’t available here");
        }
        var sealedKey = Convert.FromBase64String(o["key"]?.GetValue<string>() ?? throw new FormatException("no key"));
        var key = _protector.Unprotect(sealedKey);
        try
        {
            var copy = conn.DeepClone().AsObject();
            copy["key_pem"] = Encoding.UTF8.GetString(key);
            var file = ConnectionFile.Parse(copy.ToJsonString());
            var id = Path.GetFileName(path)[..^Suffix.Length];
            var last = o["last_address"]?.GetValue<string>();
            var imported = o["imported_at"]?.GetValue<long>() is { } t ? DateTimeOffset.FromUnixTimeMilliseconds(t) : DateTimeOffset.UnixEpoch;
            return new StoredConnection(id, file, string.IsNullOrEmpty(last) ? null : last, imported);
        }
        finally
        {
            CryptographicOperations.ZeroMemory(key);
        }
    }

    private void Write(StoredConnection c)
    {
        System.IO.Directory.CreateDirectory(_dir);
        var keyBytes = Encoding.UTF8.GetBytes(c.File.KeyPem);
        string sealedKey;
        try
        {
            sealedKey = Convert.ToBase64String(_protector.Protect(keyBytes));
        }
        finally
        {
            CryptographicOperations.ZeroMemory(keyBytes);
        }
        var o = new JsonObject
        {
            ["connection"] = c.File.ToJsonObject(includeKey: false),
            ["protection"] = _protector.Name,
            ["key"] = sealedKey,
            ["last_address"] = c.LastAddress,
            ["imported_at"] = c.ImportedAt.ToUnixTimeMilliseconds(),
        };
        var path = PathFor(c.Id);
        var tmp = path + ".tmp";
        File.WriteAllText(tmp, o.ToJsonString(ConnectionFile.JsonOpts));
        File.Move(tmp, path, overwrite: true);
    }

    public StoredConnection Add(ConnectionFile file)
    {
        var c = new StoredConnection(IdFor(file), file, null, DateTimeOffset.UtcNow);
        Write(c);
        CurrentId = c.Id;
        return c;
    }

    public void Remove(string id)
    {
        var path = PathFor(id);
        if (File.Exists(path))
        {
            File.Delete(path);
        }
        if (CurrentId == id)
        {
            CurrentId = null;
        }
    }

    public void RememberAddress(string id, string address)
    {
        var path = PathFor(id);
        if (!File.Exists(path))
        {
            return;
        }
        var c = Read(path);
        if (c.LastAddress != address)
        {
            Write(c with { LastAddress = address });
        }
    }

    public string? CurrentId
    {
        get
        {
            var p = Path.Combine(_dir, CurrentFile);
            if (!File.Exists(p))
            {
                return null;
            }
            var id = File.ReadAllText(p).Trim();
            return id.Length > 0 && File.Exists(PathFor(id)) ? id : null;
        }
        set
        {
            System.IO.Directory.CreateDirectory(_dir);
            var p = Path.Combine(_dir, CurrentFile);
            if (value is null)
            {
                if (File.Exists(p))
                {
                    File.Delete(p);
                }
            }
            else
            {
                File.WriteAllText(p, value);
            }
        }
    }

    public StoredConnection? Current()
    {
        var all = List();
        var id = CurrentId;
        return all.FirstOrDefault(c => c.Id == id) ?? all.LastOrDefault();
    }
}
