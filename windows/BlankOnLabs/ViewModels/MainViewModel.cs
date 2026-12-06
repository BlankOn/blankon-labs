using System.IO;
using System.Threading.Channels;
using System.Windows.Threading;
using BlankOnLabs.Core;
using BlankOnLabs.Core.Connection;
using CommunityToolkit.Mvvm.ComponentModel;
using CommunityToolkit.Mvvm.Input;
using System.Windows.Input;

namespace BlankOnLabs.ViewModels;

/// <summary>An imported connection offered in the switcher.</summary>
public sealed record ConnectionChoice(string Title, ICommand UseCommand);

/// <summary>What the window shows.</summary>
public enum Screen
{
    /// <summary>No connection imported yet: "Connect to Your Lab".</summary>
    NoConnection,
    Connecting,
    /// <summary>Can't reach the master: the error in full, retrying.</summary>
    Offline,
    Ready,
}

/// <summary>What the view models need from the window: notifications and dialogs.</summary>
public interface IUi
{
    void Toast(string text);
    void Error(string what, Exception e);
    BlankOnLabs.Dialogs.DialogService Dialogs { get; }
    /// <summary>Asks for a connection file (*.blankonlabs); null if cancelled.</summary>
    string? PickConnectionFile();
    System.Windows.Window Window { get; }
}

/// <summary>
/// The connection to the master and everything it knows (crates/gui/src/ui.rs):
/// connects, loads nodes/PIN/jobs/VMs/deploys, and reloads whenever the
/// master says something changed. Runs on the UI thread; network calls
/// happen in Core without blocking it.
/// </summary>
public sealed class MainViewModel : ObservableObject
{
    private readonly IConnectionStore _store;
    private readonly DispatcherTimer _clock;
    private CancellationTokenSource? _loop;
    private TaskCompletionSource _connectionChanged = new(TaskCreationOptions.RunContinuationsAsynchronously);

    public MainViewModel(IConnectionStore store)
    {
        _store = store;
        Computers = new ComputersViewModel(this);
        Vms = new VmsViewModel(this);
        Jobs = new JobsViewModel(this);
        // Keeps "last seen 5 min ago" current.
        _clock = new DispatcherTimer { Interval = TimeSpan.FromSeconds(20) };
        _clock.Tick += (_, _) => Render();
        _clock.Start();
        ImportCommand = new RelayCommand(() =>
        {
            if (Ui.PickConnectionFile() is { } path)
            {
                Import(path);
            }
        });
        RemoveConnectionCommand = new AsyncRelayCommand(RemoveConnectionAsync);
        RetryCommand = new RelayCommand(() =>
        {
            Screen = Screen.Connecting;
            Restart();
        });
    }

    public ICommand ImportCommand { get; }
    public ICommand RemoveConnectionCommand { get; }
    public ICommand RetryCommand { get; }

    /// <summary>The other imported connections, to switch to.</summary>
    public IReadOnlyList<ConnectionChoice> OtherConnections =>
        _store.List().Where(c => c.Id != Connection?.Id).Select(c => new ConnectionChoice(c.File.DisplayName, new RelayCommand(() => Switch(c.Id)))).ToList();

    public bool HasOtherConnections => OtherConnections.Count > 0;

    private async Task RemoveConnectionAsync()
    {
        if (Connection is not { } c)
        {
            return;
        }
        var q = new Confirm(
            $"Remove the Connection to {c.File.MasterName}?",
            $"This computer forgets the connection file for {c.File.Teacher}. To manage the lab from here again, import it again (or ask the lab admin for a new one).",
            "Remove");
        if (await Ui.Dialogs.ConfirmAsync(q))
        {
            RemoveCurrent();
        }
    }

    /// <summary>Set by the window once it exists.</summary>
    public IUi Ui { get; set; } = null!;

    public ComputersViewModel Computers { get; }
    public VmsViewModel Vms { get; }
    public JobsViewModel Jobs { get; }

    /// <summary>The newest data from the master.</summary>
    public LabData Data { get; private set; } = LabData.Empty;

    /// <summary>Raised after every reload (dialogs that show live data refresh on it).</summary>
    public event Action? DataChanged;

    public MasterClient? Client { get; private set; }

    /// <summary>Room used last time computers were added or deployed to, offered again.</summary>
    public string? LastRoom { get; set; }

    private Screen _screen = Screen.Connecting;
    public Screen Screen
    {
        get => _screen;
        private set
        {
            if (SetProperty(ref _screen, value))
            {
                OnPropertyChanged(nameof(IsReady));
                OnPropertyChanged(nameof(IsNoConnection));
                OnPropertyChanged(nameof(IsConnecting));
                OnPropertyChanged(nameof(IsOffline));
            }
        }
    }

    public bool IsReady => Screen == Screen.Ready;
    public bool IsNoConnection => Screen == Screen.NoConnection;
    public bool IsConnecting => Screen == Screen.Connecting;
    public bool IsOffline => Screen == Screen.Offline;

    private string _progress = Texts.Connecting;
    /// <summary>"Trying 192.168.18.240:7445…" while connecting.</summary>
    public string Progress { get => _progress; private set => SetProperty(ref _progress, value); }

    private string _offlineMessage = "";
    /// <summary>Why the master can't be reached, in full.</summary>
    public string OfflineMessage { get => _offlineMessage; private set => SetProperty(ref _offlineMessage, value); }

    private StoredConnection? _connection;
    public StoredConnection? Connection
    {
        get => _connection;
        private set
        {
            if (SetProperty(ref _connection, value))
            {
                OnPropertyChanged(nameof(ConnectionTitle));
                OnPropertyChanged(nameof(MasterName));
                OnPropertyChanged(nameof(Teacher));
            }
        }
    }

    public string ConnectionTitle => Connection?.File.DisplayName ?? "Not connected";
    public string MasterName => Connection?.File.MasterName ?? "";
    public string Teacher => Connection?.File.Teacher ?? "";

    private string _address = "";
    /// <summary>The address the app is connected to (or last tried).</summary>
    public string Address { get => _address; private set => SetProperty(ref _address, value); }

    private string _who = "";
    /// <summary>The master's name for us ("teacher budi").</summary>
    public string Who { get => _who; private set => SetProperty(ref _who, value); }


    // ------------------------------------------------------- connection loop

    /// <summary>Starts connecting (importing <paramref name="importFile"/> first, if given).</summary>
    public void Start(string? importFile)
    {
        if (importFile is not null)
        {
            Import(importFile);
        }
        Restart();
    }

    /// <summary>Drops the current connection and starts over with the current connection file.</summary>
    public void Restart()
    {
        _loop?.Cancel();
        _loop = new CancellationTokenSource();
        _ = RunAsync(_loop.Token);
    }

    private async Task RunAsync(CancellationToken ct)
    {
        while (!ct.IsCancellationRequested)
        {
            var conn = _store.Current();
            Connection = conn;
            OnPropertyChanged(nameof(OtherConnections));
            OnPropertyChanged(nameof(HasOtherConnections));
            if (conn is null)
            {
                Screen = Screen.NoConnection;
                Data = LabData.Empty;
                Render();
                _connectionChanged = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
                await Task.WhenAny(_connectionChanged.Task, Task.Delay(Timeout.Infinite, ct));
                continue;
            }
            if (Screen != Screen.Offline)
            {
                Screen = Screen.Connecting;
            }
            Exception lost;
            try
            {
                var connector = new Connector { Progress = new Progress<string>(m => Progress = m) };
                var client = await connector.ConnectAsync(conn.File, conn.LastAddress, ct);
                if (ct.IsCancellationRequested)
                {
                    client.Dispose();
                    return;
                }
                Address = client.Address;
                Who = connector.Who?.Who ?? "";
                TryRemember(conn.Id, client.Address);
                Client = client;
                lost = await SessionAsync(client, ct);
            }
            catch (OperationCanceledException) when (ct.IsCancellationRequested)
            {
                return;
            }
            catch (Exception e) when (e is MasterException or ConnectionFileException or IOException
                                          or System.Security.Cryptography.CryptographicException)
            {
                lost = e;
            }
            finally
            {
                Client?.Dispose();
                Client = null;
            }
            if (ct.IsCancellationRequested)
            {
                return;
            }
            OfflineMessage = lost.Message;
            Screen = Screen.Offline;
            try
            {
                await Task.Delay(TimeSpan.FromSeconds(3), ct);
            }
            catch (OperationCanceledException)
            {
                return;
            }
        }
    }

    private void TryRemember(string id, string address)
    {
        try
        {
            _store.RememberAddress(id, address);
        }
        catch (Exception e) when (e is IOException or UnauthorizedAccessException)
        {
            // Only a hint for next time.
        }
    }

    /// <summary>Loads everything and follows changes until the connection breaks; returns why.</summary>
    private async Task<Exception> SessionAsync(MasterClient client, CancellationToken ct)
    {
        var changes = Channel.CreateUnbounded<Exception?>();
        using var watchCts = CancellationTokenSource.CreateLinkedTokenSource(ct);
        var watch = Task.Run(async () =>
        {
            Exception end;
            try
            {
                await foreach (var _ in client.WatchAsync(watchCts.Token))
                {
                    changes.Writer.TryWrite(null);
                }
                end = new MasterException("The master closed the connection.");
            }
            catch (OperationCanceledException)
            {
                return;
            }
            catch (Exception e)
            {
                end = e;
            }
            changes.Writer.TryWrite(end);
        }, CancellationToken.None);

        try
        {
            while (true)
            {
                try
                {
                    await ReloadAsync(client, ct);
                }
                catch (MasterException e)
                {
                    return e;
                }
                Screen = Screen.Ready;
                // Wait for a change, then let a burst of them settle.
                var m = await changes.Reader.ReadAsync(ct);
                if (m is not null)
                {
                    return m;
                }
                await Task.Delay(150, ct);
                while (changes.Reader.TryRead(out var more))
                {
                    if (more is not null)
                    {
                        return more;
                    }
                }
            }
        }
        finally
        {
            await watchCts.CancelAsync();
        }
    }

    private async Task ReloadAsync(MasterClient client, CancellationToken ct)
    {
        Data = await client.LoadAsync(ct);
        Render();
        DataChanged?.Invoke();
    }

    /// <summary>Reloads now (after an action, so the UI doesn't wait for the change event).</summary>
    public async Task ReloadAsync()
    {
        if (Client is { } c)
        {
            try
            {
                await ReloadAsync(c, CancellationToken.None);
            }
            catch (MasterException)
            {
                // The session loop notices a broken connection.
            }
        }
    }

    private void Render()
    {
        Computers.Update(Data);
        Vms.Update(Data);
        Jobs.Update(Data);
    }

    // ------------------------------------------------------- connections

    /// <summary>Imports a connection file and makes it current. False (with a message shown) if it can't be used.</summary>
    public bool Import(string path)
    {
        ConnectionFile file;
        try
        {
            file = ConnectionFile.Parse(File.ReadAllText(path));
        }
        catch (Exception e) when (e is ConnectionFileException or IOException or UnauthorizedAccessException)
        {
            Ui.Error("Couldn’t import the connection file", e);
            return false;
        }
        try
        {
            _store.Add(file);
        }
        catch (Exception e) when (e is IOException or UnauthorizedAccessException or System.Security.Cryptography.CryptographicException)
        {
            Ui.Error("Couldn’t save the connection", e);
            return false;
        }
        Ui.Toast($"Connection to {file.MasterName} imported");
        _connectionChanged.TrySetResult();
        Screen = Screen.Connecting;
        Restart();
        return true;
    }

    public void Switch(string id)
    {
        _store.CurrentId = id;
        Screen = Screen.Connecting;
        Restart();
    }

    public void RemoveCurrent()
    {
        if (Connection is { } c)
        {
            _store.Remove(c.Id);
            Data = LabData.Empty;
            Screen = Screen.Connecting;
            Restart();
        }
    }

    /// <summary>The client, or an error toast saying we're not connected.</summary>
    public MasterClient? ClientOrComplain(string what)
    {
        if (Client is null)
        {
            Ui.Error(what, new MasterException("Not connected to the master."));
        }
        return Client;
    }

    /// <summary>
    /// Runs a request; on failure shows "<paramref name="what"/>: why".
    /// Returns the result, or default on failure.
    /// </summary>
    public async Task<(bool Ok, T? Value)> Call<T>(string what, Func<MasterClient, Task<T>> f)
    {
        var c = ClientOrComplain(what);
        if (c is null)
        {
            return (false, default);
        }
        try
        {
            return (true, await f(c));
        }
        catch (MasterException e)
        {
            Ui.Error(what, e);
            return (false, default);
        }
    }

    public async Task<bool> Call(string what, Func<MasterClient, Task> f) =>
        (await Call(what, async c =>
        {
            await f(c);
            return true;
        })).Ok;
}
