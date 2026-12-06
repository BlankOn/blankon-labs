using System.Windows;
using System.Windows.Controls;
using System.Windows.Input;
using BlankOnLabs.Core;
using BlankOnLabs.ViewModels;
using Wpf.Ui.Controls;
using TextBlock = System.Windows.Controls.TextBlock;
using TextBox = Wpf.Ui.Controls.TextBox;

namespace BlankOnLabs.Dialogs;

/// <summary>
/// Content dialogs over one window (its <see cref="ContentDialogHost"/>):
/// questions, small forms, and forms that stay open while their request
/// runs and show its error in full.
/// </summary>
public sealed class DialogService(ContentDialogHost host)
{
    public ContentDialogHost Host { get; } = host;

    public ContentDialog Create(string title, object content, string? primary, string close = "Cancel", bool destructive = false) =>
        new(Host)
        {
            Title = title,
            Content = content,
            PrimaryButtonText = primary ?? "",
            IsPrimaryButtonEnabled = primary is not null,
            CloseButtonText = close,
            PrimaryButtonAppearance = destructive ? ControlAppearance.Danger : ControlAppearance.Primary,
            // Destructive questions default to Cancel, like the GTK app.
            DefaultButton = destructive ? ContentDialogButton.Close : ContentDialogButton.Primary,
            DialogMaxWidth = 560,
        };

    public static TextBlock Body(string text) => new()
    {
        Text = text,
        TextWrapping = TextWrapping.Wrap,
        Margin = new Thickness(0, 0, 0, 4),
    };

    public static StackPanel Stack(params UIElement[] children)
    {
        var p = new StackPanel();
        foreach (var c in children)
        {
            if (c is FrameworkElement fe && p.Children.Count > 0 && fe.Margin == default)
            {
                fe.Margin = new Thickness(0, 12, 0, 0);
            }
            p.Children.Add(c);
        }
        return p;
    }

    public static TextBox Entry(string placeholder, string text) => new()
    {
        PlaceholderText = placeholder,
        Text = text,
        ClearButtonEnabled = false,
        MinWidth = 380,
    };

    /// <summary>A question with Cancel and one other button; true if that button was chosen.</summary>
    public async Task<bool> ConfirmAsync(Confirm q, UIElement? extra = null)
    {
        var content = extra is null ? (UIElement)Body(q.Body) : Stack(Body(q.Body), extra);
        var d = Create(q.Heading, content, q.Button, destructive: q.Destructive);
        return await d.ShowAsync() == ContentDialogResult.Primary;
    }

    /// <summary>Reset: the question, and a choice of image when the computers have more than one.</summary>
    public async Task<string?> ResetAsync(Confirm q, IReadOnlyList<string> images, int def)
    {
        ComboBox? picker = null;
        UIElement? extra = null;
        if (images.Count > 1)
        {
            picker = new ComboBox { ItemsSource = images, SelectedIndex = def, MinWidth = 220, HorizontalAlignment = HorizontalAlignment.Left };
            extra = Stack(new TextBlock { Text = "Image", FontWeight = FontWeights.SemiBold }, picker);
        }
        if (!await ConfirmAsync(q, extra))
        {
            return null;
        }
        return picker?.SelectedItem as string ?? images.ElementAtOrDefault(def) ?? "local-baseline";
    }

    /// <summary>One line of text; null if cancelled. The button needs some text.</summary>
    public async Task<string?> PromptAsync(string title, string body, string placeholder, string initial, string button)
    {
        var entry = Entry(placeholder, initial);
        var d = Create(title, Stack(Body(body), entry), button);
        d.IsPrimaryButtonEnabled = initial.Trim().Length > 0;
        entry.TextChanged += (_, _) => d.IsPrimaryButtonEnabled = entry.Text.Trim().Length > 0;
        entry.KeyDown += (_, e) =>
        {
            if (e.Key == Key.Enter && entry.Text.Trim().Length > 0)
            {
                d.Hide(ContentDialogResult.Primary);
            }
        };
        d.Loaded += (_, _) => entry.Focus();
        var r = await d.ShowAsync();
        return r == ContentDialogResult.Primary ? entry.Text.Trim() : null;
    }

    /// <summary>
    /// Shows a form whose primary button runs <paramref name="submit"/>
    /// while the dialog stays open; a failure is shown in the dialog in full
    /// and the teacher can try again. True once it succeeded.
    /// </summary>
    public async Task<bool> FormAsync(ContentDialog d, UIElement form, Func<Task> submit)
    {
        var error = new InfoBar { Severity = InfoBarSeverity.Error, IsClosable = false, IsOpen = false, Title = "" };
        var busy = new ProgressRing { IsIndeterminate = true, Width = 20, Height = 20, Visibility = Visibility.Collapsed, HorizontalAlignment = HorizontalAlignment.Left };
        d.Content = null; // `form` may be the content so far: it gets a new parent
        d.Content = Stack(form, error, busy);
        var done = false;
        var running = false;
        d.Closing += async (_, e) =>
        {
            if (done || e.Result != ContentDialogResult.Primary)
            {
                if (running)
                {
                    e.Cancel = true; // let it finish
                }
                return;
            }
            e.Cancel = true;
            if (running)
            {
                return;
            }
            running = true;
            var wasEnabled = d.IsPrimaryButtonEnabled;
            d.IsPrimaryButtonEnabled = false;
            busy.Visibility = Visibility.Visible;
            error.IsOpen = false;
            try
            {
                await submit();
                done = true;
            }
            catch (MasterException ex)
            {
                error.Message = ex.Message;
                error.IsOpen = true;
            }
            finally
            {
                running = false;
                busy.Visibility = Visibility.Collapsed;
                d.IsPrimaryButtonEnabled = wasEnabled;
            }
            if (done)
            {
                d.Hide(ContentDialogResult.Primary);
            }
        };
        await d.ShowAsync();
        return done;
    }

    /// <summary>Rename a computer and/or move it to another room.</summary>
    public Task<bool> EditNodeAsync(string name, string room, Func<string, string, Task> save)
    {
        var newName = Entry("Name", name);
        var newRoom = Entry("Room", room);
        var form = Stack(
            new TextBlock { Text = "Name", FontWeight = FontWeights.SemiBold }, newName,
            new TextBlock { Text = "Room", FontWeight = FontWeights.SemiBold }, newRoom);
        var d = Create(Texts.EditHeading(name), form, "Save");
        void Check() => d.IsPrimaryButtonEnabled = newName.Text.Trim().Length > 0 && newRoom.Text.Trim().Length > 0;
        newName.TextChanged += (_, _) => Check();
        newRoom.TextChanged += (_, _) => Check();
        return FormAsync(d, form, () => save(newName.Text.Trim(), newRoom.Text.Trim()));
    }
}

/// <summary>Toasts (a Snackbar) and dialogs of one window.</summary>
public sealed class WindowUi(Window window, SnackbarPresenter snackbars, ContentDialogHost dialogs) : IUi
{
    public Window Window { get; } = window;
    public DialogService Dialogs { get; } = new(dialogs);

    public string? PickConnectionFile()
    {
        var d = new Microsoft.Win32.OpenFileDialog
        {
            Title = "Import Connection File",
            Filter = "BlankOn Labs connection (*.blankonlabs)|*.blankonlabs|All files (*.*)|*.*",
            CheckFileExists = true,
        };
        return d.ShowDialog(Window) == true ? d.FileName : null;
    }

    public void Toast(string text) => Show(text, "", ControlAppearance.Secondary, TimeSpan.FromSeconds(4));

    public void Error(string what, Exception e) => Show(what, e.Message, ControlAppearance.Danger, TimeSpan.FromSeconds(8));

    private void Show(string title, string message, ControlAppearance appearance, TimeSpan timeout)
    {
        var bar = new Snackbar(snackbars)
        {
            Title = title,
            Content = string.IsNullOrEmpty(message) ? null : message,
            Appearance = appearance,
            Timeout = timeout,
            IsCloseButtonEnabled = true,
        };
        bar.Show();
    }
}
