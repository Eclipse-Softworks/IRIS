// The rclcpp-backed entities shared by the bridge's translation units.
#pragma once

#include <atomic>
#include <condition_variable>
#include <thread>
#include <unordered_map>
#include <chrono>
#include <deque>
#include <memory>
#include <mutex>
#include <string>
#include <vector>

#include <rclcpp/rclcpp.hpp>
#include <rclcpp_lifecycle/lifecycle_node.hpp>

#include "bridge.hpp"

namespace iris_ros2
{

// A ROS 2 context with its own executor. Every node created in it is added to
// that executor, and every callback the executor runs queues an Event here.
struct ContextEntity : Entity, EventQueue
{
  const char * kind() const override {return "context";}

  rclcpp::Context::SharedPtr context;
  std::shared_ptr<rclcpp::executors::SingleThreadedExecutor> executor;

  // Held while a thread runs the executor; rclcpp executors are not reentrant.
  std::timed_mutex spin_mutex;

  // Lets a thread of the bridge run the executor from now on, so that what
  // arrives is taken in at once whatever the program is doing.
  void serve_in_background();
  bool in_background() const {return background_.joinable();}

  // Waits until an event is queued, a group becomes free or a moment passes;
  // `seen` is what `changes()` gave before the program looked last.
  uint64_t changes();
  void wait_for_change(uint64_t seen, std::chrono::steady_clock::time_point until);

  // Events of the sources in one group are given to one thread at a time. The
  // thread has the group until it asks for its next event, or lets go of it.
  int64_t add_group();
  void join_group(int64_t group, int64_t source);
  void release_groups();

  static constexpr size_t MAX_QUEUED_EVENTS = 10000;

  void push(Event event) override;
  // The next deliverable event, resolving late-bound payloads.
  bool pop(Event & out);
  size_t pending();
  // Events discarded because the queue was full.
  uint64_t dropped();

  // Registers `message` as a handle that lives until this thread's next
  // `iris_ros2_spin_once` on this context, or until `scope` is released.
  int64_t keep_scoped(MessagePtr message, int64_t scope);
  // Releases this thread's scoped handles (scope 0), or one scope's.
  void release_scope(int64_t scope);

  // The text of the event that `iris_ros2_spin_once` gave this thread last;
  // in a thread that has asked for none, of the last one given to any.
  void set_text(std::string text);
  std::string text();

  ~ContextEntity() override;

private:
  std::mutex queue_mutex_;
  std::deque<Event> queue_;
  uint64_t dropped_ = 0;
  struct Scoped
  {
    int64_t scope;
    int64_t handle;
    std::thread::id thread;
  };
  std::vector<Scoped> scoped_;
  std::unordered_map<std::thread::id, std::string> texts_;
  std::string last_text_;
  // Signalled with `queue_mutex_`, together with `changes_`.
  std::condition_variable changed_;
  uint64_t changes_ = 0;
  struct Group
  {
    bool taken = false;
    std::thread::id by;
  };
  std::vector<Group> groups_;                         // group n is at n - 1
  std::unordered_map<int64_t, int64_t> group_of_;     // source handle -> group
  std::thread background_;
  std::shared_ptr<std::atomic<bool>> stopping_ = std::make_shared<std::atomic<bool>>(false);
};

// An rclcpp::Node or an rclcpp_lifecycle::LifecycleNode; everything the
// bridge creates on a node goes through its node interfaces, so both kinds
// get the same publishers, services, timers, parameters and tf2 support.
struct NodeEntity : Entity
{
  const char * kind() const override {return "node";}

  std::shared_ptr<ContextEntity> ctx;
  rclcpp::Node::SharedPtr node;
  rclcpp_lifecycle::LifecycleNode::SharedPtr lifecycle;
  rclcpp::node_interfaces::OnSetParametersCallbackHandle::SharedPtr on_set_parameters;

  rclcpp::node_interfaces::NodeBaseInterface::SharedPtr base() const;
  rclcpp::node_interfaces::NodeGraphInterface::SharedPtr graph() const;
  rclcpp::node_interfaces::NodeTopicsInterface::SharedPtr topics() const;
  rclcpp::node_interfaces::NodeServicesInterface::SharedPtr services() const;
  rclcpp::node_interfaces::NodeTimersInterface::SharedPtr timers() const;
  rclcpp::node_interfaces::NodeClockInterface::SharedPtr clock_interface() const;
  rclcpp::node_interfaces::NodeLoggingInterface::SharedPtr logging() const;
  rclcpp::node_interfaces::NodeParametersInterface::SharedPtr parameters() const;
  rclcpp::node_interfaces::NodeWaitablesInterface::SharedPtr waitables() const;
  rclcpp::Clock::SharedPtr clock() const;
  rclcpp::Logger logger() const;

  // False on a lifecycle node outside the active state: its publishers are
  // managed, as rclcpp_lifecycle's are, and drop what they are given.
  bool publishing_enabled() const;

  // The value a lifecycle callback returns (0 success, 1 failure, 2 error),
  // by callback: 1 configure, 2 cleanup, 3 activate, 4 deactivate,
  // 5 shutdown, 6 error.
  int transition_result(int callback) const;
  void set_transition_result(int callback, int result);

  ~NodeEntity() override;

private:
  mutable std::mutex results_mutex_;
  int transition_results_[8] = {0, 0, 0, 0, 0, 0, 0, 0};
};

std::shared_ptr<ContextEntity> context_of(int64_t handle);
std::shared_ptr<NodeEntity> node_of(int64_t handle);

// Runs the context's executor until `ready()` holds or `timeout_ms` passes
// (negative: no limit). Returns `ready()`.
bool spin_until(ContextEntity & ctx, int64_t timeout_ms, const std::function<bool()> & ready);
// Executes work that is already waiting, without blocking.
void spin_ready(ContextEntity & ctx);

// Registers `entity` under its node and returns the handle, or destroys the
// half-built entity and rethrows if `build` fails.
template<class T, class F>
int64_t create_under(const std::shared_ptr<NodeEntity> & node, std::shared_ptr<T> entity, F && build)
{
  int64_t handle = registry().add(entity, node->handle);
  try {
    build(*entity);
  } catch (...) {
    registry().destroy(handle);
    throw;
  }
  return handle;
}

}  // namespace iris_ros2
